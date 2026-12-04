mod item_data_provider;
mod paste_observer;
mod paste_task;
pub mod pasteboard_context;

pub use paste_task::paste_task_seq;
pub use pasteboard_context::{
    has_rustdesk_downloaded_files, has_rustdesk_file_url_owner, is_downloaded_file_url,
};

pub fn should_handle_msg(msg: &crate::ClipboardFile) -> bool {
    matches!(
        msg,
        crate::ClipboardFile::FormatList { .. }
            | crate::ClipboardFile::FormatDataResponse { .. }
            | crate::ClipboardFile::FileContentsResponse { .. }
            | crate::ClipboardFile::TryEmpty
    )
}
