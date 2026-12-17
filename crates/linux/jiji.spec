Name:           jiji
Version:        %{jiji_version}
Release:        1
Summary:        Desktop workbench and CLI for Jujutsu repositories
License:        FSL-1.1-MIT
URL:            https://jijiworkbench.com/

# rpmbuild detects linked libraries. GPUI also loads fonts and graphics at runtime.
Requires:       git-core, fontconfig, dejavu-sans-mono-fonts, dejavu-sans-fonts
Requires:       vulkan-loader, libX11, libwayland-client
Recommends:     mesa-vulkan-drivers, xdg-utils

# The Rust build already stripped the programs. Keep the exact bytes tested
# in the archive and DEB, without generating a separate debuginfo package.
%global debug_package %{nil}
%global __os_install_post %{nil}
%global _build_id_links none
%global _binary_payload w4.xzdio

%description
Review diffs, rewrite a stack of changes and coordinate pull requests.
This development build includes jiji-desktop and the jiji command.

%install
mkdir -p "%{buildroot}/usr"
cp -a "%{payload}/bin" "%{payload}/share" "%{buildroot}/usr/"
install -Dm644 "%{payload}/LICENSE" "%{buildroot}/usr/share/licenses/jiji/LICENSE"
install -Dm644 "%{payload}/platforms.md" "%{buildroot}/usr/share/doc/jiji/platforms.md"

%files
%defattr(0644,root,root,0755)
%attr(0755,root,root) /usr/bin/jiji
%attr(0755,root,root) /usr/bin/jiji-desktop
/usr/share/applications/com.lauf.jiji.desktop
/usr/share/icons/hicolor/*/apps/com.lauf.jiji.png
/usr/share/metainfo/com.lauf.jiji.metainfo.xml
%license /usr/share/licenses/jiji
%doc /usr/share/doc/jiji
