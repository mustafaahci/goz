//! goz-winfs: the thin unsafe Win32 layer.
//!
//! Contract: this crate produces and consumes raw byte buffers, plain typed
//! structs, and opaque handles only. It never parses ioctl record payloads
//! (USN records, MFT enum output, file-layout entries): all interpretation
//! lives in `goz-core`, where it is testable from fixtures on any OS. This
//! crate deliberately does NOT depend on `goz-core` (enforced in CI), which
//! keeps the boundary honest in both directions.
//!
//! On non-Windows targets the crate compiles to nothing, so `cargo test
//! --workspace` stays green everywhere.

#[cfg(windows)]
mod error;
#[cfg(windows)]
mod ioctl;
#[cfg(windows)]
mod util;

#[cfg(windows)]
mod admin;
#[cfg(windows)]
mod cancel_io;
#[cfg(windows)]
mod clock;
#[cfg(windows)]
mod console;
#[cfg(windows)]
mod device_notify;
#[cfg(windows)]
mod dir_list;
#[cfg(windows)]
mod dir_watch;
#[cfg(windows)]
mod elevation;
#[cfg(windows)]
mod file_layout;
#[cfg(windows)]
mod file_stat;
#[cfg(windows)]
mod install;
#[cfg(windows)]
mod journal;
#[cfg(windows)]
mod links;
#[cfg(windows)]
mod number_format;
#[cfg(windows)]
mod pages;
#[cfg(windows)]
mod pipe_sd;
#[cfg(windows)]
mod pipe_trust;
#[cfg(windows)]
mod process;
#[cfg(windows)]
mod service;
#[cfg(windows)]
mod time_zone;
#[cfg(windows)]
mod volume;
#[cfg(windows)]
mod working_set;

#[cfg(all(windows, test))]
mod test_support;

#[cfg(windows)]
pub use error::WinError;

#[cfg(windows)]
pub use admin::{
    NewFile, current_process_is_elevated_admin, pipe_client_is_elevated_admin, private_folder,
    write_admin_only,
};
#[cfg(windows)]
pub use cancel_io::{ThreadIoHandle, cancel_synchronous_io, current_thread_io_handle};
#[cfg(windows)]
pub use clock::awake_time;

#[cfg(windows)]
pub use console::{ansi_to_string, ctrl_c_flag, persistent_handler, pipe_client_process_id};
#[cfg(windows)]
pub use device_notify::{DeviceEvent, DeviceNotification};
#[cfg(windows)]
pub use dir_list::{DirList, ListRead};
#[cfg(windows)]
pub use dir_watch::{DirWatch, WatchRead};
#[cfg(windows)]
pub use number_format::{NumberFormat, number_format};
#[cfg(windows)]
pub use pages::{PAGE_BYTES, PAGES_ALIGN, decommit_tail, map_pages, unmap_pages};
#[cfg(windows)]
pub use time_zone::{TimeZone, first_day_of_week, short_date_order};
#[cfg(windows)]
pub use working_set::{SelfMemory, pin_working_set, self_memory, trim_working_set};

#[cfg(windows)]
pub use elevation::{enable_volume_privileges, is_elevated};

#[cfg(windows)]
pub use volume::{
    VolumeHandle, VolumeInfo, enumerate_volumes, open_volume, volume_seeks, volume_serial,
    volume_total_bytes,
};

#[cfg(windows)]
pub use journal::{
    ERROR_JOURNAL_DELETE_IN_PROGRESS, ERROR_JOURNAL_ENTRY_DELETED, ERROR_JOURNAL_NOT_ACTIVE,
    JournalInfo, JournalQuery, create_usn_journal, enum_usn_data, mft_record_count,
    query_usn_journal, read_usn_journal,
};

#[cfg(windows)]
pub use file_layout::{query_file_layout, query_file_layout_raw};

#[cfg(windows)]
pub use links::link_paths;

#[cfg(windows)]
pub use file_stat::{
    FileBasic, FileStat, VolumeHint, basic_info, basic_info_by_path, long_path, stat_file,
};

#[cfg(windows)]
pub use pipe_sd::{PipeSecurity, build_pipe_security};

#[cfg(windows)]
pub use pipe_trust::{pipe_bytes_available, pipe_server_is_trusted};

#[cfg(windows)]
pub use process::{command_line, process_age};

#[cfg(windows)]
pub use service::{ServiceState, service_state};

#[cfg(windows)]
pub use install::{program_files_dir, remove_at_reboot};
