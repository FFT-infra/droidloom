//! Host Xiaomi Focus Pen Pro evdev reader (barrel gestures + `ABS_BRAKE` posture).
//!
//! The Focus Pen Pro exposes its tip, pressure and tilt on `NVTCapacitivePenP81c`,
//! which reaches Android through Wayland `zwp_tablet_manager_v2`, while two
//! Focus Pen Pro extensions do not travel over Wayland tablet-v2:
//!
//! 1. Its four barrel gestures (pinch, double-tap, slide up, slide down) arrive
//!    on a separate virtual evdev node (`Xiaomi Focus Pen Pro Gestures`,
//!    `BTN_6..=BTN_9`). `libinput` ignores buttons-only nodes without axes.
//! 2. Its IMU-fused barrel rotation angle arrives on `NVTCapacitivePenP81c` as
//!    `EV_ABS ABS_BRAKE` (`0..360` / signed degrees). `libinput` does not map
//!    `ABS_BRAKE` to `zwp_tablet_tool_v2::rotation`.
//!
//! This watcher monitors `/dev/input` with `inotify` (just like `controllers.rs`),
//! opens both nodes read-only and non-exclusively (no `EVIOCGRAB`) when present,
//! and feeds gesture keys and posture updates directly to the active Android task.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CString, OsStr};
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

const INPUT_DIR: &str = "/dev/input";
const GESTURE_DEVICE_NAME: &str = "Xiaomi Focus Pen Pro Gestures";
const POSTURE_DEVICE_NAME: &str = "NVTCapacitivePenP81c";
/// Linux `EV_KEY`.
const EV_KEY: u16 = 0x01;
/// Linux `EV_ABS`.
const EV_ABS: u16 = 0x03;
/// Linux `KEY_MAX`.
const KEY_MAX: usize = 0x2ff;
/// Linux `ABS_MAX`.
const ABS_MAX: usize = 0x3f;
/// Linux `ABS_BRAKE` (`0x0a`), used by Focus Pen Pro for barrel roll posture.
const ABS_BRAKE: u16 = 0x0a;
/// `BTN_6`..=`BTN_9` (pinch, double-tap, slide up, slide down).
pub(super) const GESTURE_BUTTON_FIRST: u32 = 0x106;
pub(super) const GESTURE_BUTTON_LAST: u32 = 0x109;

/// One decoded gesture button press or release in evdev scan-code space.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct GestureEvent {
    /// Linux evdev keycode (`BTN_6`..=`BTN_9`, `262..=265`).
    pub(super) keycode: u32,
    /// `true` on press, `false` on release.
    pub(super) pressed: bool,
}

/// One decoded Focus Pen Pro evdev event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PenEvent {
    Gesture(GestureEvent),
    /// Normalized barrel roll angle in whole degrees `0..360`.
    Posture { angle_deg: u32 },
}

enum NodeKind {
    Gestures { pressed: BTreeSet<u32> },
    Posture { last_angle: Option<u32> },
}

struct OpenNode {
    fd: OwnedFd,
    kind: NodeKind,
}

/// Watches `/dev/input` for the Focus Pen Pro gesture and posture nodes and
/// drains them on demand from the presenter's `poll` loop.
pub(super) struct PenGestures {
    watch: Option<OwnedFd>,
    nodes: BTreeMap<Vec<u8>, OpenNode>,
}

impl PenGestures {
    /// Starts watching `/dev/input` and opens any matching nodes already present.
    pub(super) fn watch() -> Self {
        Self::watch_at(Path::new(INPUT_DIR))
    }

    fn watch_at(directory: &Path) -> Self {
        let watch = watch_dir(directory)
            .map_err(|error| {
                eprintln!(
                    "Droidloom pen gestures: cannot watch {}: {error}",
                    directory.display()
                );
            })
            .ok();
        let mut gestures = Self {
            watch,
            nodes: BTreeMap::new(),
        };
        if let Ok(entries) = fs::read_dir(directory) {
            for entry in entries.flatten() {
                gestures.consider(directory, entry.file_name().as_bytes());
            }
        }
        gestures
    }

    /// All descriptors to monitor for `POLLIN`: the `inotify` watch plus open pen nodes.
    pub(super) fn fds(&self) -> impl Iterator<Item = RawFd> + '_ {
        self.watch
            .as_ref()
            .map(AsRawFd::as_raw_fd)
            .into_iter()
            .chain(self.nodes.values().map(|node| node.fd.as_raw_fd()))
    }

    /// Handles readability on any watched descriptor and returns decoded pen events.
    pub(super) fn handle_ready(&mut self, descriptors: &[libc::pollfd]) -> Vec<PenEvent> {
        let mut events = Vec::new();
        if let Some(watch_fd) = self.watch.as_ref().map(AsRawFd::as_raw_fd)
            && descriptors
                .iter()
                .any(|pfd| pfd.fd == watch_fd && pfd.revents & libc::POLLIN != 0)
        {
            self.read_watch(Path::new(INPUT_DIR), &mut events);
        }

        let ready_names: Vec<(Vec<u8>, i16)> = self
            .nodes
            .iter()
            .filter_map(|(name, node)| {
                let raw = node.fd.as_raw_fd();
                descriptors
                    .iter()
                    .find(|pfd| pfd.fd == raw && pfd.revents != 0)
                    .map(|pfd| (name.clone(), pfd.revents))
            })
            .collect();

        for (name, revents) in ready_names {
            let mut disconnected = revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0;
            if revents & libc::POLLIN != 0
                && let Some(node) = self.nodes.get_mut(&name)
                && !drain_node(node, &mut events)
            {
                disconnected = true;
            }
            if disconnected {
                self.close_node(&name, &mut events);
            }
        }
        events
    }

    fn read_watch(&mut self, directory: &Path, events: &mut Vec<PenEvent>) {
        let Some(watch) = &self.watch else {
            return;
        };
        let raw = watch.as_raw_fd();
        let mut buffer = [0_u64; 512];
        loop {
            // SAFETY: `buffer` is writable for its byte length.
            let read = unsafe {
                libc::read(
                    raw,
                    buffer.as_mut_ptr().cast(),
                    std::mem::size_of_val(&buffer),
                )
            };
            let Ok(read) = usize::try_from(read) else {
                return;
            };
            // SAFETY: the kernel wrote `read` initialized bytes.
            let bytes = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), read) };
            let mut offset = 0;
            while offset + std::mem::size_of::<libc::inotify_event>() <= bytes.len() {
                // SAFETY: the kernel emits complete `inotify_event` headers.
                let event = unsafe {
                    bytes
                        .as_ptr()
                        .add(offset)
                        .cast::<libc::inotify_event>()
                        .read_unaligned()
                };
                let name_start = offset + std::mem::size_of::<libc::inotify_event>();
                let name_end = (name_start + event.len as usize).min(bytes.len());
                let name = &bytes[name_start..name_end];
                let name = &name[..name.iter().position(|b| *b == 0).unwrap_or(name.len())];
                if event.mask & libc::IN_DELETE != 0 {
                    self.close_node(name, events);
                } else if event.mask & (libc::IN_CREATE | libc::IN_ATTRIB) != 0 {
                    self.consider(directory, name);
                }
                offset = name_end;
            }
        }
    }

    fn close_node(&mut self, name: &[u8], events: &mut Vec<PenEvent>) {
        if let Some(node) = self.nodes.remove(name)
            && let NodeKind::Gestures { pressed } = node.kind
        {
            for keycode in pressed {
                events.push(PenEvent::Gesture(GestureEvent {
                    keycode,
                    pressed: false,
                }));
            }
        }
    }

    fn consider(&mut self, directory: &Path, name: &[u8]) {
        if !name.starts_with(b"event") || self.nodes.contains_key(name) {
            return;
        }
        let path = directory.join(OsStr::from_bytes(name));
        let Some(fd) = open_readonly(&path) else {
            return;
        };
        let (kind, label) = if is_pen_gesture_device(&fd) {
            (
                NodeKind::Gestures {
                    pressed: BTreeSet::new(),
                },
                GESTURE_DEVICE_NAME,
            )
        } else if is_pen_posture_device(&fd) {
            (NodeKind::Posture { last_angle: None }, POSTURE_DEVICE_NAME)
        } else {
            return;
        };
        eprintln!(
            "Droidloom pen gestures: watching {} ({})",
            label,
            path.display()
        );
        self.nodes.insert(name.to_vec(), OpenNode { fd, kind });
    }
}

/// Drains non-blocking `input_event` structs from an open pen node.
/// Returns `false` if the device disconnected or returned a fatal error.
fn drain_node(node: &mut OpenNode, out: &mut Vec<PenEvent>) -> bool {
    let mut batch = [std::mem::MaybeUninit::<libc::input_event>::uninit(); 32];
    let elem_size = std::mem::size_of::<libc::input_event>();
    let mut latest_posture: Option<u32> = None;
    let alive = loop {
        // SAFETY: `batch` is writable for `32 * elem_size` bytes.
        let read = unsafe {
            libc::read(
                node.fd.as_raw_fd(),
                batch.as_mut_ptr().cast(),
                batch.len() * elem_size,
            )
        };
        if read < 0 {
            let err = io::Error::last_os_error();
            break matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            );
        }
        let Ok(read) = usize::try_from(read) else {
            break false;
        };
        if read == 0 {
            break false;
        }
        let count = read / elem_size;
        for slot in &batch[..count] {
            // SAFETY: the kernel initialized `count` complete `libc::input_event` values.
            let ev = unsafe { slot.assume_init() };
            match &mut node.kind {
                NodeKind::Gestures { pressed } => {
                    if let Some(gesture) = decode_input_event(ev.type_, ev.code, ev.value) {
                        let changed = if gesture.pressed {
                            pressed.insert(gesture.keycode)
                        } else {
                            pressed.remove(&gesture.keycode)
                        };
                        if changed {
                            out.push(PenEvent::Gesture(gesture));
                        }
                    }
                }
                NodeKind::Posture { .. } => {
                    if let Some(angle_deg) = decode_posture_event(ev.type_, ev.code, ev.value) {
                        latest_posture = Some(angle_deg);
                    }
                }
            }
        }
    };
    if let (NodeKind::Posture { last_angle }, Some(angle_deg)) = (&mut node.kind, latest_posture)
        && *last_angle != Some(angle_deg)
    {
        *last_angle = Some(angle_deg);
        out.push(PenEvent::Posture { angle_deg });
    }
    alive
}

fn decode_input_event(event_type: u16, code: u16, value: i32) -> Option<GestureEvent> {
    if event_type != EV_KEY {
        return None;
    }
    let keycode = u32::from(code);
    if !(GESTURE_BUTTON_FIRST..=GESTURE_BUTTON_LAST).contains(&keycode) {
        return None;
    }
    let pressed = match value {
        0 => false,
        1 => true,
        _ => return None,
    };
    Some(GestureEvent { keycode, pressed })
}

fn decode_posture_event(event_type: u16, code: u16, value: i32) -> Option<u32> {
    if event_type != EV_ABS || code != ABS_BRAKE {
        return None;
    }
    // `xiaomi-sheng-thp` computes `fmod(atan2(sin, cos) * 180 / pi, 360.0)`
    // which yields signed degrees `[-180, 180]`, while stock HyperOS reports
    // `0..360`. Wrapping via Euclidean remainder preserves exact angle mod 360
    // inside Android's `[0.0, 1.0]` `AXIS_LTRIGGER` / `AXIS_BRAKE` range.
    Some(value.rem_euclid(360) as u32)
}

fn watch_dir(directory: &Path) -> io::Result<OwnedFd> {
    // SAFETY: plain syscall; the return value is checked before wrapping.
    let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fresh descriptor owned exclusively here.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let path = CString::new(directory.as_os_str().as_bytes())?;
    // SAFETY: valid inotify fd and NUL-terminated path.
    if unsafe {
        libc::inotify_add_watch(
            fd.as_raw_fd(),
            path.as_ptr(),
            libc::IN_CREATE | libc::IN_ATTRIB | libc::IN_DELETE,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

fn open_readonly(path: &Path) -> Option<OwnedFd> {
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: NUL-terminated path; fd checked before ownership transfer.
    let raw =
        unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if raw >= 0 {
        // SAFETY: fresh descriptor owned exclusively here.
        Some(unsafe { OwnedFd::from_raw_fd(raw) })
    } else {
        None
    }
}

const fn evdev_read(nr: u64, size: usize) -> u64 {
    (2 << 30) | ((size as u64) << 16) | ((b'E' as u64) << 8) | nr
}

fn is_pen_gesture_device(fd: &OwnedFd) -> bool {
    if device_name(fd).as_deref() != Some(GESTURE_DEVICE_NAME) {
        return false;
    }
    let mut keys = [0_u8; KEY_MAX / 8 + 1];
    // EVIOCGBIT(EV_KEY, len)
    let request = evdev_read(0x20 + u64::from(EV_KEY), keys.len());
    // SAFETY: `keys` is writable for the length encoded in `request`.
    if unsafe { libc::ioctl(fd.as_raw_fd(), request as _, keys.as_mut_ptr()) } < 0 {
        return false;
    }
    (GESTURE_BUTTON_FIRST..=GESTURE_BUTTON_LAST).all(|code| {
        let idx = code as usize;
        keys[idx / 8] & (1 << (idx % 8)) != 0
    })
}

fn is_pen_posture_device(fd: &OwnedFd) -> bool {
    if device_name(fd).as_deref() != Some(POSTURE_DEVICE_NAME) {
        return false;
    }
    let mut axes = [0_u8; ABS_MAX / 8 + 1];
    // EVIOCGBIT(EV_ABS, len)
    let request = evdev_read(0x20 + u64::from(EV_ABS), axes.len());
    // SAFETY: `axes` is writable for the length encoded in `request`.
    if unsafe { libc::ioctl(fd.as_raw_fd(), request as _, axes.as_mut_ptr()) } < 0 {
        return false;
    }
    let idx = usize::from(ABS_BRAKE);
    axes[idx / 8] & (1 << (idx % 8)) != 0
}

fn device_name(fd: &OwnedFd) -> Option<String> {
    let mut name = [0_u8; 128];
    // EVIOCGNAME(len)
    let request = evdev_read(0x06, name.len());
    // SAFETY: `name` is writable for the length encoded in `request`.
    let length = unsafe { libc::ioctl(fd.as_raw_fd(), request as _, name.as_mut_ptr()) };
    let length = usize::try_from(length).ok()?.min(name.len());
    let name = &name[..length];
    let name = &name[..name.iter().position(|b| *b == 0).unwrap_or(name.len())];
    Some(String::from_utf8_lossy(name).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_only_focus_pen_pro_gesture_buttons() {
        assert_eq!(
            decode_input_event(EV_KEY, 262, 1),
            Some(GestureEvent {
                keycode: 262,
                pressed: true,
            })
        );
        assert_eq!(
            decode_input_event(EV_KEY, 265, 0),
            Some(GestureEvent {
                keycode: 265,
                pressed: false,
            })
        );
        // Ignore auto-repeat (value=2), non-key events, and out-of-range codes.
        assert_eq!(decode_input_event(EV_KEY, 262, 2), None);
        assert_eq!(decode_input_event(0, 262, 1), None);
        assert_eq!(decode_input_event(EV_KEY, 261, 1), None);
        assert_eq!(decode_input_event(EV_KEY, 266, 1), None);
        assert_eq!(decode_input_event(EV_KEY, 331, 1), None);
    }

    #[test]
    fn normalizes_signed_and_unsigned_brake_angles() {
        assert_eq!(decode_posture_event(EV_ABS, ABS_BRAKE, 0), Some(0));
        assert_eq!(decode_posture_event(EV_ABS, ABS_BRAKE, 90), Some(90));
        assert_eq!(decode_posture_event(EV_ABS, ABS_BRAKE, 360), Some(0));
        assert_eq!(decode_posture_event(EV_ABS, ABS_BRAKE, -92), Some(268));
        assert_eq!(decode_posture_event(EV_ABS, ABS_BRAKE, -180), Some(180));
        assert_eq!(decode_posture_event(EV_ABS, 0x00, 100), None);
        assert_eq!(decode_posture_event(EV_KEY, ABS_BRAKE, 1), None);
    }

    #[test]
    fn disconnect_releases_held_gesture_buttons() {
        let mut gestures = PenGestures {
            watch: None,
            nodes: BTreeMap::new(),
        };
        let mut pipe = [0_i32; 2];
        // SAFETY: valid 2-int array for pipe2.
        assert_eq!(
            unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) },
            0
        );
        // SAFETY: fresh pipe descriptors.
        let read_fd = unsafe { OwnedFd::from_raw_fd(pipe[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(pipe[1]) };

        let mut pressed = BTreeSet::new();
        pressed.insert(262);
        pressed.insert(264);
        gestures.nodes.insert(
            b"event24".to_vec(),
            OpenNode {
                fd: read_fd,
                kind: NodeKind::Gestures { pressed },
            },
        );
        drop(write_fd);

        let raw = gestures.nodes[b"event24".as_slice()].fd.as_raw_fd();
        let pfd = [libc::pollfd {
            fd: raw,
            events: libc::POLLIN,
            revents: libc::POLLIN | libc::POLLHUP,
        }];
        let released = gestures.handle_ready(&pfd);
        assert_eq!(
            released,
            vec![
                PenEvent::Gesture(GestureEvent {
                    keycode: 262,
                    pressed: false,
                }),
                PenEvent::Gesture(GestureEvent {
                    keycode: 264,
                    pressed: false,
                }),
            ]
        );
        assert!(gestures.nodes.is_empty());
    }
}
