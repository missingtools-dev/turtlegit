# RPM spec for TurtleGIT. It packages the already built release binary and the files staged by
# packaging/install.sh (nothing is compiled by rpmbuild); packaging/build-packages.sh passes
# --define "tg_version ..." and --define "tg_stage <dir>" (the staged /usr tree).
%global debug_package %{nil}
%global _build_id_links none
%global __strip /bin/true

Name:           turtlegit
Version:        %{tg_version}
Release:        1
Summary:        Dual-pane file manager with TortoiseGit-style git tools
License:        GPL-3.0-or-later
URL:            https://github.com/missingtools-dev/turtlegit
BuildArch:      x86_64

# The toolkit loads these at run time (dlopen), so rpmbuild's ELF scan cannot see them.
Requires:       fontconfig
Requires:       freetype
Requires:       libX11
Requires:       libX11-xcb
Requires:       libxcb
Requires:       libXcursor
Requires:       libXi
Requires:       libXrender
Requires:       libxkbcommon
Requires:       libxkbcommon-x11
Requires:       libwayland-client
Requires:       libwayland-egl
Requires:       mesa-libGL
Requires:       mesa-libEGL
Recommends:     git
Recommends:     openssh-clients
Recommends:     xdg-utils
Recommends:     glib2
# administrator mode (pkexec + the installed polkit policy)
Recommends:     polkit
Recommends:     libsecret

%description
TurtleGIT is a Total Commander style dual-pane file manager with git status
overlays and a context menu of common git commands.

%install
mkdir -p %{buildroot}
cp -a %{tg_stage}/. %{buildroot}/

%files
%license /usr/share/licenses/turtlegit/LICENSE
/usr/bin/turtlegit
/usr/share/applications/turtlegit.desktop
/usr/share/icons/hicolor/scalable/apps/turtlegit.svg
/usr/share/metainfo/io.github.missingtools_dev.TurtleGit.metainfo.xml
/usr/share/polkit-1/actions/io.github.missingtools_dev.TurtleGit.policy

%changelog
* %{tg_date} TurtleGIT contributors <noreply@example.invalid> - %{tg_version}-1
- Packaged by packaging/build-packages.sh
