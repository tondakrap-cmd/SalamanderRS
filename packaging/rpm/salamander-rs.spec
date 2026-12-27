# RPM for AlmaLinux / RHEL 9 and 10 (GNOME), built from a prebuilt binary by
# packaging/rpm/build-rpm.sh. libsodium is linked statically (EPEL 10 has another soname),
# so only packages from BaseOS and AppStream are required.

%global debug_package %{nil}
%global __os_install_post %{nil}

Name:           salamander-rs
Version:        %{pkg_version}
Release:        1
Summary:        Dual-pane file manager inspired by Open Salamander
Summary(cs):    Dvoupanelový správce souborů inspirovaný Open Salamanderem
License:        GPL-3.0-or-later
URL:            https://github.com/tondakrap-cmd/SalamanderRS
ExclusiveArch:  x86_64
AutoReqProv:    no

Requires:       glibc >= 2.34
Requires:       gtk4 >= 4.12
Requires:       glib2 >= 2.68
Requires:       libarchive >= 3.5
Requires:       openssh-clients
# A file, because AlmaLinux 9 has it in curl-minimal, which conflicts with curl.
Requires:       /usr/bin/curl
Recommends:     polkit
Requires:       hicolor-icon-theme
Provides:       salamander-rs = %{version}-%{release}

%description
Salamander RS is a dual-pane file manager for the GNOME desktop inspired by
Open Salamander: keyboard-driven panels, copy/move with conflict handling,
archives (zip, tar, 7z, ...), POSIX permissions, ACLs and extended attributes,
and remote servers over SSH/SFTP with an encrypted password vault and an
audit log.

%description -l cs
Salamander RS je dvoupanelový správce souborů pro GNOME inspirovaný Open
Salamanderem: ovládání klávesnicí, kopírování a přesun s řešením konfliktů,
archivy (zip, tar, 7z, …), oprávnění, ACL a rozšířené atributy a vzdálené
servery přes SSH/SFTP se šifrovaným trezorem hesel a auditním logem.

%install
install -Dm0755 %{_sourcedir}/salamander-rs %{buildroot}%{_bindir}/salamander-rs
install -Dm0644 %{_sourcedir}/cz.k4.salamander-rs.desktop %{buildroot}%{_datadir}/applications/cz.k4.salamander-rs.desktop
install -Dm0644 %{_sourcedir}/salamander-rs.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/salamander-rs.svg
install -Dm0644 %{_sourcedir}/LICENSE %{buildroot}%{_datadir}/licenses/%{name}/LICENSE
install -Dm0644 %{_sourcedir}/README.md %{buildroot}%{_docdir}/%{name}/README.md

%files
%{_bindir}/salamander-rs
%{_datadir}/applications/cz.k4.salamander-rs.desktop
%{_datadir}/icons/hicolor/scalable/apps/salamander-rs.svg
%license %{_datadir}/licenses/%{name}/LICENSE
%doc %{_docdir}/%{name}/README.md

%changelog
* Sun Dec 27 2026 Salamander RS contributors - 0.19.0-1
- Restoring of databases from backups, also to another server
- Warnings about values that a backup of a database does not keep exactly

* Sun Dec 27 2026 Salamander RS contributors - 0.18.0-1
- Cancelling a login to an SSH or database server ends it at once
- Filter in the list of servers, sizes of databases, tables shown as a grid

* Sat Dec 26 2026 Salamander RS contributors - 0.17.0-1
- MariaDB and MySQL servers in the panels, read only, with a backup to SQL or CSV
- Changed settings of a connected SSH server make a new connection

* Sat Dec 26 2026 Salamander RS contributors - 0.16.0-1
- PDF pages and text of Word and Excel documents in the preview and the viewer

* Sat Dec 26 2026 Salamander RS contributors - 0.15.0-1
- Undo of the last operation, restoring from the trash, operations in the background
- Comparison of two files, search for duplicates, checksums, context menu, drag and drop
- Moving deletes only what was copied, unreadable settings are not overwritten

* Fri Dec 25 2026 Salamander RS contributors - 0.14.0-1
- Tablet layout and size map in the Android application

* Fri Dec 25 2026 Salamander RS contributors - 0.13.0-1
- OneDrive and Google Drive accounts opened in the panels
- Shared folders (SMB), trash, viewer, editor and keyboard control in the Android application

* Fri Dec 25 2026 Salamander RS contributors - 0.12.0-1
- OneDrive, Google Drive and SFTP servers in the Android application
- An archive that cannot be created no longer leaks memory

* Thu Dec 24 2026 Salamander RS contributors - 0.11.0-1
- Tree of directories in the preview, with the files of the selected one below it
- Typing a name in the tree finds a directory or a file

* Thu Dec 24 2026 Salamander RS contributors - 0.10.0-1
- Preview of the file under the cursor in the place of the other panel (Ctrl+P)
- The viewer recognizes Windows-1250, ISO 8859-2 and UTF-16, and the encoding can be chosen

* Thu Dec 24 2026 Salamander RS contributors - 0.9.0-1
- Filter of names in the active panel next to the menu (Ctrl+F)
- Hot paths are opened, saved and removed under a star in the heading of each panel
- Instances of the program no longer lose hot paths of each other

* Wed Dec 23 2026 Salamander RS contributors - 0.8.0-1
- New versions are found on GitHub and installed from the application

* Wed Dec 23 2026 Salamander RS contributors - 0.7.6-1
- Slow disks, network shares and cloud folders no longer freeze the program; a message
  with an animation says what it waits for
- Places open at once and are completed as the drives answer

* Wed Dec 23 2026 Salamander RS contributors - 0.7.5-1
- Button opening places and volumes before the path of each panel
- Windows: places offer OneDrive folders and synchronized SharePoint libraries

* Wed Dec 23 2026 Salamander RS contributors - 0.7.4-1
- The size map is shown in the place of the other panel and follows the cursor
- Check marks of the size map and hidden items in the menu

* Tue Dec 22 2026 Salamander RS contributors - 0.7.3-1
- Synchronization keeps directories with content changed since the comparison
- Windows: refuse server names with a drive, fix batch renames differing in case

* Tue Dec 22 2026 Salamander RS contributors - 0.7.2-1
- Fix changes of 7z archives containing symbolic links with libarchive 3.8

* Tue Dec 22 2026 Salamander RS contributors - 0.7.1-1
- Fixes of the Windows version: file clipboard, types of symbolic links

* Mon Dec 21 2026 Salamander RS contributors - 0.7.0-1
- Batch rename with preview and undo
- Synchronization of directories, also with SFTP servers
- Size map of a directory in the panel

* Mon Dec 21 2026 Salamander RS contributors - 0.6.0-1
- Common code base for Linux, Windows and Android

* Sun Oct 25 2026 Salamander RS contributors - 0.5.1-1
- First RPM build for AlmaLinux 9 and 10
