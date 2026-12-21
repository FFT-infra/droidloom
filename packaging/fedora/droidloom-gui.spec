%define _build_id_links none
%global debug_package %{nil}
%global _enable_debug_package 0
%global __os_install_post %{nil}
%define _binary_payload w3.zstdio
%{!?stage_dir:%global stage_dir %{_topdir}/../stage-gui}
%{!?pkg_version:%global pkg_version 0.1.0}
%{!?pkg_release:%global pkg_release 69}

Name:           droidloom-gui
Version:        %{pkg_version}
Release:        %{pkg_release}%{?dist}
Summary:        Droidloom window: whether Android runs, its apps, and how each runs
License:        GPL-3.0-or-later
URL:            https://github.com/denialwm/droidloom
ExclusiveArch:  x86_64 aarch64
AutoReqProv:    no
Requires:       glibc, libgcc, libwayland-client, libxkbcommon, fontconfig, vulkan-loader

%description
Droidloom graphical control window for managing Android runtime status,
per-app actions, renderer, webcams, and pen cursor settings.

%install
mkdir -p "%{buildroot}"
cp -a "%{stage_dir}/usr" "%{buildroot}/usr"

%files
%defattr(-,root,root,-)
/usr/bin/droidloom-gui
/usr/share/applications/org.droidloom.Droidloom.desktop
/usr/share/droidloom-gui/SOURCE_LOCK.json
/usr/share/licenses/droidloom-gui/LICENSE
