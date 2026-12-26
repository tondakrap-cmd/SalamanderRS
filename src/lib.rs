//! Salamander RS: the file operations core and, with the `gui` feature, the GTK application.
//!
//! The Android application links only the core (see `android/`), so nothing outside the
//! modules marked `gui` may depend on GTK.

// The Android library uses a part of the core only.
#![cfg_attr(not(feature = "gui"), allow(dead_code))]

mod archive;
mod arrived;
#[cfg(any(windows, test))]
mod cloud;
mod copied;
// The desktop application uses only the cloud services, its servers are in `remote`.
#[cfg(any(feature = "gui", target_os = "android", test))]
#[cfg_attr(feature = "gui", allow(dead_code))]
mod drive;
mod model;
mod names;
mod needle;
mod ops;
mod overwritten;
mod pace;
mod portable;
mod rename;
mod search;
#[cfg(any(target_os = "android", test))]
mod textfile;
#[cfg(any(target_os = "android", test))]
mod trashcan;
mod stored;
mod text;
mod treemap;
#[cfg_attr(unix, path = "sys_unix.rs")]
#[cfg_attr(windows, path = "sys_windows.rs")]
mod sys;
#[cfg_attr(unix, path = "xattr_unix.rs")]
#[cfg_attr(windows, path = "xattr_windows.rs")]
mod xattr;

#[cfg(target_os = "android")]
mod android;
#[cfg(any(target_os = "android", test))]
mod mobile;
#[cfg(any(target_os = "android", test))]
mod size_map;

#[cfg(feature = "gui")]
mod app;
#[cfg(feature = "gui")]
mod archive_ui;
#[cfg(any(feature = "gui", target_os = "android", test))]
mod attrs;
#[cfg(feature = "gui")]
mod checksum;
#[cfg(feature = "gui")]
mod clipboard;
#[cfg(feature = "gui")]
mod cloud_drives;
#[cfg(feature = "gui")]
mod cloud_ui;
#[cfg(feature = "gui")]
mod compare_ui;
#[cfg(feature = "gui")]
mod config;
#[cfg(feature = "gui")]
mod dialogs;
#[cfg(feature = "gui")]
mod document;
#[cfg(any(feature = "gui", test))]
mod duplicates;
#[cfg(feature = "gui")]
mod duplicates_ui;
#[cfg(any(feature = "gui", test))]
mod filediff;
#[cfg(feature = "gui")]
mod find;
#[cfg(feature = "gui")]
mod holders;
#[cfg(feature = "gui")]
mod panel;
#[cfg(feature = "gui")]
mod pdf_view;
#[cfg(feature = "gui")]
mod places;
#[cfg(feature = "gui")]
mod preview;
#[cfg(feature = "gui")]
mod props;
#[cfg(any(feature = "gui", target_os = "android", test))]
mod remote;
#[cfg(feature = "gui")]
mod remote_ui;
#[cfg(feature = "gui")]
mod rename_ui;
#[cfg(feature = "gui")]
mod settings;
#[cfg(feature = "gui")]
mod sheet_format;
#[cfg(feature = "gui")]
mod sodium;
#[cfg(feature = "gui")]
mod sql;
#[cfg(feature = "gui")]
mod sql_ui;
#[cfg(feature = "gui")]
mod sync;
#[cfg(feature = "gui")]
mod sync_ui;
#[cfg(feature = "gui")]
mod table_view;
#[cfg(feature = "gui")]
mod terminal;
#[cfg(feature = "gui")]
mod tree;
#[cfg(feature = "gui")]
mod tree_ui;
#[cfg(feature = "gui")]
mod trash_ui;
#[cfg(feature = "gui")]
mod trashed;
#[cfg(feature = "gui")]
mod treemap_ui;
#[cfg(feature = "gui")]
mod update;
#[cfg(feature = "gui")]
mod vault;
#[cfg(feature = "gui")]
mod viewer;
#[cfg(feature = "gui")]
mod wait;
#[cfg(feature = "gui")]
mod window;

#[cfg(feature = "gui")]
pub use app::run;
