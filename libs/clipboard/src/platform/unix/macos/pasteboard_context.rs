use super::{
    item_data_provider::create_pasteboard_file_url_provider,
    paste_observer::PasteObserver,
    paste_task::{FileContentsResponse, PasteTask},
    pasteboard_guard::{catch_appkit_exceptions, lock_pasteboard},
};
use crate::{
    platform::unix::{
        filetype::FileDescription, FILECONTENTS_FORMAT_NAME, FILEDESCRIPTORW_FORMAT_NAME,
    },
    send_data, ClipboardFile, CliprdrError, CliprdrServiceContext, ProgressPercent,
};
use hbb_common::{bail, log, ResultType};
use objc2::{msg_send_id, rc::autoreleasepool, rc::Id, runtime::ProtocolObject, ClassType};
use objc2_app_kit::{NSPasteboard, NSPasteboardTypeFileURL};
use objc2_foundation::{NSArray, NSString, NSURL};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{channel, Receiver, RecvTimeoutError, Sender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, SystemTime},
};

lazy_static::lazy_static! {
    static ref PASTE_OBSERVER_INFO: Arc<Mutex<Option<PasteObserverInfo>>> = Default::default();
    // The file list the peer last announced, until its descriptors arrive.
    static ref ANNOUNCED_LIST: Mutex<Option<AnnouncedList>> = Default::default();
}

// Whether the running paste task is a download made ahead of any paste. Such a
// download is dropped when the peer copies something else; a paste the user
// started in Finder is not.
static DOWNLOAD_AHEAD_ACTIVE: AtomicBool = AtomicBool::new(false);

pub const TEMP_FILE_PREFIX: &str = ".rustdesk_";
const RUSTDESK_FILE_URL_OWNER_TYPE: &str = "com.rustdesk.file-url-owner";
// Marks files downloaded ahead. A different mark from the lazy placeholder's:
// the placeholder is wiped when the session ends, because nothing could fill
// it any more, while downloaded files are complete and stay pasteable.
const RUSTDESK_DOWNLOADED_FILE_OWNER_TYPE: &str = "com.rustdesk.file-url-downloaded";

// A copied list up to this size is downloaded as soon as the peer copies it,
// and the pasteboard then holds the real files under their real names. That is
// what lets a paste land in a chat box, a mail, or any app, not only in a
// Finder folder: those read the file the pasteboard names, and the lazy
// placeholder below is an empty file with another name until Finder has copied
// it somewhere this process can see. A larger list keeps the lazy way, so
// copying a huge folder on the peer does not transfer it before anyone pastes.
const DOWNLOAD_AHEAD_LIMIT: u64 = 512 * 1024 * 1024;
const DOWNLOAD_AHEAD_DIR: &str = "rustdesk-clipboard-files";
// Earlier downloads kept besides the new one: an app may still be reading the
// files of the paste before this copy.
const DOWNLOAD_AHEAD_KEPT: usize = 2;

struct AnnouncedList {
    conn_id: i32,
    file_descriptor_id: i32,
}

#[derive(Default, Debug, Clone, PartialEq)]
pub(super) struct PasteObserverInfo {
    pub file_descriptor_id: i32,
    pub conn_id: i32,
    pub source_path: String,
    pub target_path: String,
}

impl PasteObserverInfo {
    fn exit_msg() -> Self {
        Self::default()
    }
}

struct ContextInfo {
    tx: Sender<io::Result<PasteObserverInfo>>,
    handle: thread::JoinHandle<()>,
}

pub struct PasteboardContext {
    pasteboard: Id<NSPasteboard>,
    observer: Arc<Mutex<PasteObserver>>,
    tx_handle: Option<ContextInfo>,
    tx_remove_file: Option<Sender<String>>,
    remove_file_handle: Option<thread::JoinHandle<()>>,
    tx_paste_task: Sender<FileContentsResponse>,
    paste_task: Arc<Mutex<PasteTask>>,
}

unsafe impl Send for PasteboardContext {}
unsafe impl Sync for PasteboardContext {}

impl Drop for PasteboardContext {
    fn drop(&mut self) {
        self.observer.lock().unwrap().stop();
        if let Some(tx_handle) = self.tx_handle.take() {
            if tx_handle.tx.send(Ok(PasteObserverInfo::exit_msg())).is_ok() {
                tx_handle.handle.join().ok();
            }
        }
    }
}

impl CliprdrServiceContext for PasteboardContext {
    fn set_is_stopped(&mut self) -> Result<(), CliprdrError> {
        Ok(())
    }

    fn empty_clipboard(&mut self, conn_id: i32) -> Result<bool, CliprdrError> {
        Ok(self.empty_clipboard_(conn_id))
    }

    fn server_clip_file(&mut self, conn_id: i32, msg: ClipboardFile) -> Result<(), CliprdrError> {
        self.server_clip_file_(conn_id, msg)
    }

    fn get_progress_percent(&self) -> Option<ProgressPercent> {
        self.paste_task.lock().unwrap().progress_percent()
    }

    fn cancel(&mut self) {
        self.paste_task.lock().unwrap().cancel();
    }
}

impl PasteboardContext {
    fn init(&mut self) {
        let (tx_remove_file, rx_remove_file) = channel();
        let handle_remove_file = Self::init_thread_remove_file(rx_remove_file);
        self.tx_remove_file = Some(tx_remove_file.clone());
        self.remove_file_handle = Some(handle_remove_file);

        let (tx, rx) = channel();
        let observer: Arc<Mutex<PasteObserver>> = self.observer.clone();
        let handle = Self::init_thread_observer(tx_remove_file, rx, observer);
        self.tx_handle = Some(ContextInfo { tx, handle });
    }

    fn init_thread_observer(
        tx_remove_file: Sender<String>,
        rx: Receiver<io::Result<PasteObserverInfo>>,
        observer: Arc<Mutex<PasteObserver>>,
    ) -> thread::JoinHandle<()> {
        let exit_msg = PasteObserverInfo::exit_msg();
        thread::spawn(move || loop {
            match rx.recv() {
                Ok(Ok(task_info)) => {
                    if task_info == exit_msg {
                        log::debug!("pasteboard item data provider: exit");
                        break;
                    }
                    tx_remove_file.send(task_info.source_path.clone()).ok();
                    observer.lock().unwrap().start(task_info);
                }
                Ok(Err(e)) => {
                    log::error!("pasteboard item data provider, inner error: {e}");
                }
                Err(e) => {
                    log::error!("pasteboard item data provider, error: {e}");
                    break;
                }
            }
        })
    }

    fn init_thread_remove_file(rx: Receiver<String>) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            let mut cur_file: Option<String> = None;
            loop {
                match rx.recv_timeout(Duration::from_secs(30)) {
                    Ok(path) => {
                        if let Some(file) = cur_file.take() {
                            if !file.is_empty() {
                                std::fs::remove_file(&file).ok();
                            }
                        }
                        if !path.is_empty() {
                            cur_file = Some(path);
                        }
                    }
                    Err(e) => {
                        if let Some(file) = cur_file.take() {
                            if !file.is_empty() {
                                std::fs::remove_file(&file).ok();
                            }
                        }
                        if e == RecvTimeoutError::Disconnected {
                            break;
                        }
                    }
                }
            }
        })
    }

    // Just removing the file can also make paste option in the context menu disappear.
    fn empty_clipboard_(&mut self, _conn_id: i32) -> bool {
        self.tx_remove_file
            .as_ref()
            .map(|tx| tx.send("".to_string()).ok());
        true
    }

    fn temp_files_count() -> usize {
        let mut count = 0;
        if let Ok(entries) = std::fs::read_dir("/tmp") {
            for entry in entries {
                if let Ok(entry) = entry {
                    let path = entry.path();
                    if path.is_file() {
                        if let Some(file_name) = path.file_name() {
                            if let Some(file_name_str) = file_name.to_str() {
                                if file_name_str.starts_with(TEMP_FILE_PREFIX) {
                                    count += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        count
    }

    fn server_clip_file_(&mut self, conn_id: i32, msg: ClipboardFile) -> Result<(), CliprdrError> {
        match msg {
            ClipboardFile::FormatList { format_list } => {
                let temp_files = Self::temp_files_count();
                if temp_files >= 3 {
                    // The temp files should be 0 or 1 in normal case.
                    // We should not continue to paste files if there are more than 3 temp files.
                    return Err(CliprdrError::CommonError {
                        description: format!(
                            "too many temp files, current: {}, limit: {}",
                            temp_files, 3
                        ),
                    });
                }

                let task_lock = self.paste_task.lock().unwrap();
                if !task_lock.is_finished() {
                    if DOWNLOAD_AHEAD_ACTIVE.load(Ordering::SeqCst) {
                        // Nobody asked for those files yet and the peer's clipboard
                        // has moved on.
                        task_lock.cancel();
                    } else {
                        return Err(CliprdrError::CommonError {
                            description: "previous file paste task is not finished".to_string(),
                        });
                    }
                }
                drop(task_lock);
                self.handle_format_list(conn_id, format_list)?;
            }
            ClipboardFile::FormatDataResponse {
                msg_flags,
                format_data,
            } => {
                self.handle_format_data_response(conn_id, msg_flags, format_data)?;
            }
            ClipboardFile::FileContentsResponse {
                msg_flags,
                stream_id,
                requested_data,
            } => {
                self.handle_file_contents_response(conn_id, msg_flags, stream_id, requested_data)?;
            }
            ClipboardFile::TryEmpty => self.handle_try_empty(conn_id),
            _ => {}
        }
        Ok(())
    }

    fn handle_format_list(
        &self,
        conn_id: i32,
        format_list: Vec<(i32, String)>,
    ) -> Result<(), CliprdrError> {
        if let Some(tx_handle) = self.tx_handle.as_ref() {
            if !format_list
                .iter()
                .find(|(_, name)| name == FILECONTENTS_FORMAT_NAME)
                .map(|(id, _)| *id)
                .is_some()
            {
                return Err(CliprdrError::CommonError {
                    description: "no file contents format found".to_string(),
                });
            };
            let Some(file_descriptor_id) = format_list
                .iter()
                .find(|(_, name)| name == FILEDESCRIPTORW_FORMAT_NAME)
                .map(|(id, _)| *id)
            else {
                return Err(CliprdrError::CommonError {
                    description: "no file descriptor format found".to_string(),
                });
            };

            // Ask for the list now. Its size decides between downloading ahead and
            // the lazy placeholder, see DOWNLOAD_AHEAD_LIMIT.
            ANNOUNCED_LIST.lock().unwrap().replace(AnnouncedList {
                conn_id,
                file_descriptor_id,
            });
            let request = ClipboardFile::FormatDataRequest {
                requested_format_id: file_descriptor_id,
            };
            if let Err(e) = send_data(conn_id, request) {
                log::warn!("failed to request the copied file list, pasting lazily: {e}");
                ANNOUNCED_LIST.lock().unwrap().take();
                autoreleasepool(|_| {
                    self.set_clipboard_item(tx_handle, conn_id, file_descriptor_id)
                })?;
            }
        } else {
            return Err(CliprdrError::CommonError {
                description: "pasteboard context is not inited".to_string(),
            });
        }
        Ok(())
    }

    /// The descriptors of a list the peer has just copied, before any paste.
    fn handle_announced_list(
        &self,
        announced: AnnouncedList,
        msg_flags: i32,
        format_data: Vec<u8>,
    ) -> Result<(), CliprdrError> {
        if msg_flags != 0x1 {
            return Err(CliprdrError::InvalidRequest {
                description: format!("clipboard format data failed, msg_flags: {msg_flags}"),
            });
        }
        let files = FileDescription::parse_file_descriptors(format_data, announced.conn_id)?;
        if files.is_empty() {
            return Ok(());
        }
        let total_size = files
            .iter()
            .fold(0u64, |total, file| total.saturating_add(file.size));
        if total_size > DOWNLOAD_AHEAD_LIMIT {
            log::info!("copied files are {total_size} bytes, they are downloaded when pasted in Finder");
            return self.set_lazy_clipboard_item(announced.conn_id, announced.file_descriptor_id);
        }
        let target_dir = match new_download_ahead_dir(&download_ahead_root()) {
            Ok(dir) => dir,
            Err(e) => {
                log::warn!("no directory to download copied files into, pasting lazily: {e}");
                return self
                    .set_lazy_clipboard_item(announced.conn_id, announced.file_descriptor_id);
            }
        };
        let mut task_lock = self.paste_task.lock().unwrap();
        DOWNLOAD_AHEAD_ACTIVE.store(true, Ordering::SeqCst);
        if !task_lock.start_with(
            target_dir.clone(),
            files,
            None,
            Some(Box::new(publish_downloaded_files)),
        ) {
            DOWNLOAD_AHEAD_ACTIVE.store(false, Ordering::SeqCst);
            std::fs::remove_dir_all(&target_dir).ok();
            return Err(CliprdrError::CommonError {
                description: "previous file paste task is not finished".to_string(),
            });
        }
        Ok(())
    }

    fn set_lazy_clipboard_item(
        &self,
        conn_id: i32,
        file_descriptor_id: i32,
    ) -> Result<(), CliprdrError> {
        let Some(tx_handle) = self.tx_handle.as_ref() else {
            return Err(CliprdrError::CommonError {
                description: "pasteboard context is not inited".to_string(),
            });
        };
        autoreleasepool(|_| self.set_clipboard_item(tx_handle, conn_id, file_descriptor_id))
    }

    fn set_clipboard_item(
        &self,
        tx_handle: &ContextInfo,
        conn_id: i32,
        file_descriptor_id: i32,
    ) -> Result<(), CliprdrError> {
        let tx = tx_handle.tx.clone();
        let provider = create_pasteboard_file_url_provider(
            PasteObserverInfo {
                file_descriptor_id,
                conn_id,
                source_path: "".to_string(),
                target_path: "".to_string(),
            },
            tx,
        );
        let _pasteboard = lock_pasteboard();
        let written = catch_appkit_exceptions(|| unsafe {
            let types = NSArray::from_vec(vec![NSString::from_str(
                &NSPasteboardTypeFileURL.to_string(),
            )]);
            let item = objc2_app_kit::NSPasteboardItem::new();
            item.setDataProvider_forTypes(&ProtocolObject::from_id(provider), &types);
            item.setString_forType(
                &NSString::from_str(""),
                &NSString::from_str(RUSTDESK_FILE_URL_OWNER_TYPE),
            );
            self.pasteboard.clearContents();
            self.pasteboard
                .writeObjects(&Id::cast(NSArray::from_vec(vec![item])))
        })?;
        if !written {
            return Err(CliprdrError::CommonError {
                description: "failed to write objects".to_string(),
            });
        }
        Ok(())
    }

    fn handle_format_data_response(
        &self,
        conn_id: i32,
        msg_flags: i32,
        format_data: Vec<u8>,
    ) -> Result<(), CliprdrError> {
        log::debug!("handle format data response, msg_flags: {msg_flags}");
        let announced = {
            let mut lock = ANNOUNCED_LIST.lock().unwrap();
            if lock.as_ref().is_some_and(|list| list.conn_id == conn_id) {
                lock.take()
            } else {
                None
            }
        };
        if let Some(announced) = announced {
            return self.handle_announced_list(announced, msg_flags, format_data);
        }
        if msg_flags != 0x1 {
            remove_paste_placeholder();
            return Err(CliprdrError::InvalidRequest {
                description: format!("clipboard format data failed, msg_flags: {msg_flags}"),
            });
        }

        let mut task_lock = self.paste_task.lock().unwrap();
        let target_path = PASTE_OBSERVER_INFO
            .lock()
            .unwrap()
            .as_ref()
            .map(|task| task.target_path.clone());
        let Some(target_path) = target_path else {
            return Err(CliprdrError::CommonError {
                description: "failed to get parent path".to_string(),
            });
        };
        let Some(target_dir) = Path::new(&target_path).parent() else {
            remove_paste_placeholder();
            return Err(CliprdrError::CommonError {
                description: "failed to get parent path".to_string(),
            });
        };
        if !target_dir.exists() {
            remove_paste_placeholder();
            return Err(CliprdrError::CommonError {
                description: "target path does not exist".to_string(),
            });
        }
        let target_dir = target_dir.to_owned();
        match FileDescription::parse_file_descriptors(format_data, conn_id) {
            Ok(files) => {
                let placeholder = take_paste_placeholder();
                DOWNLOAD_AHEAD_ACTIVE.store(false, Ordering::SeqCst);
                if !task_lock.start(target_dir, files, placeholder.clone()) {
                    if let Some(path) = placeholder {
                        std::fs::remove_file(path).ok();
                    }
                    return Err(CliprdrError::CommonError {
                        description: "previous file paste task is not finished".to_string(),
                    });
                }
                Ok(())
            }
            Err(e) => {
                remove_paste_placeholder();
                Err(e)
            }
        }
    }

    fn handle_file_contents_response(
        &self,
        conn_id: i32,
        msg_flags: i32,
        stream_id: i32,
        requested_data: Vec<u8>,
    ) -> Result<(), CliprdrError> {
        log::debug!("handle file contents response");
        self.tx_paste_task
            .send(FileContentsResponse {
                conn_id,
                msg_flags,
                stream_id,
                requested_data,
            })
            .ok();
        Ok(())
    }

    fn handle_try_empty(&mut self, conn_id: i32) {
        log::debug!("empty_clipboard called");
        let ret = self.empty_clipboard_(conn_id);
        log::debug!(
            "empty_clipboard called, conn_id {}, return {}",
            conn_id,
            ret
        );
    }
}

fn download_ahead_root() -> PathBuf {
    std::env::temp_dir().join(DOWNLOAD_AHEAD_DIR)
}

/// A new, empty directory for one copied list, so every file keeps the name it
/// has on the peer. The oldest earlier directories are removed first.
fn new_download_ahead_dir(root: &Path) -> io::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::create_dir_all(root)?;
    // Copied files are the user's own; other accounts on this Mac do not read them.
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).ok();
    let mut earlier: Vec<(SystemTime, PathBuf)> = std::fs::read_dir(root)?
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .map(|entry| {
            let modified = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            (modified, entry.path())
        })
        .collect();
    earlier.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, path) in earlier.into_iter().skip(DOWNLOAD_AHEAD_KEPT) {
        std::fs::remove_dir_all(path).ok();
    }
    let dir = root.join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir(&dir)?;
    Ok(dir)
}

/// What the user copied: the files and folders at the top of the list. The
/// rest of the list is what is inside those folders.
fn top_level_paths(dir: &Path, files: &[FileDescription]) -> Vec<PathBuf> {
    let mut names: Vec<String> = Vec::new();
    for file in files {
        let name = file.name.to_string_lossy();
        let Some(first) = name.split(['/', '\\']).find(|part| !part.is_empty()) else {
            continue;
        };
        if !names.iter().any(|known| known == first) {
            names.push(first.to_owned());
        }
    }
    names
        .into_iter()
        .map(|name| dir.join(name))
        .filter(|path| path.exists())
        .collect()
}

fn publish_downloaded_files(dir: &Path, files: &[FileDescription]) {
    DOWNLOAD_AHEAD_ACTIVE.store(false, Ordering::SeqCst);
    let paths = top_level_paths(dir, files);
    if paths.is_empty() {
        log::warn!("copied files were downloaded but none is in {}", dir.display());
        return;
    }
    match autoreleasepool(|_| write_file_urls(&paths)) {
        Ok(()) => log::info!("{} copied item(s) are ready to paste", paths.len()),
        Err(e) => log::error!("failed to put the copied files on the pasteboard: {e}"),
    }
}

/// Puts real files on the general pasteboard, each as its own item. The owner
/// type marks them as ours, so they are not sent back to the peer as a copy
/// made on this side, see `has_rustdesk_downloaded_files`.
fn write_file_urls(paths: &[PathBuf]) -> Result<(), CliprdrError> {
    let _pasteboard = lock_pasteboard();
    let written = catch_appkit_exceptions(|| unsafe {
        let pasteboard: Option<Id<NSPasteboard>> =
            msg_send_id![NSPasteboard::class(), generalPasteboard];
        let Some(pasteboard) = pasteboard else {
            return Err(CliprdrError::CommonError {
                description: "failed to get general pasteboard".to_string(),
            });
        };
        let mut items = Vec::new();
        for path in paths {
            // NSURL does the percent-encoding a name with spaces or non-ASCII needs.
            let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
            let Some(text) = url.absoluteString() else {
                continue;
            };
            let item = objc2_app_kit::NSPasteboardItem::new();
            item.setString_forType(&text, &NSPasteboardTypeFileURL);
            item.setString_forType(
                &NSString::from_str(""),
                &NSString::from_str(RUSTDESK_DOWNLOADED_FILE_OWNER_TYPE),
            );
            items.push(item);
        }
        if items.is_empty() {
            return Err(CliprdrError::CommonError {
                description: "no file url to write".to_string(),
            });
        }
        pasteboard.clearContents();
        Ok(pasteboard.writeObjects(&Id::cast(NSArray::from_vec(items))))
    })??;
    if !written {
        return Err(CliprdrError::CommonError {
            description: "failed to write objects".to_string(),
        });
    }
    Ok(())
}

fn take_paste_placeholder() -> Option<PathBuf> {
    let info = PASTE_OBSERVER_INFO.lock().unwrap().take()?;
    if info.target_path.is_empty() {
        None
    } else {
        Some(PathBuf::from(info.target_path))
    }
}

fn remove_paste_placeholder() {
    if let Some(path) = take_paste_placeholder() {
        std::fs::remove_file(path).ok();
    }
}

fn handle_paste_result(task_info: &PasteObserverInfo) {
    log::info!(
        "file {} is pasted to {}",
        &task_info.source_path,
        &task_info.target_path
    );
    if Path::new(&task_info.target_path).parent().is_none() {
        log::error!(
            "failed to get parent path of {}, no need to perform pasting",
            &task_info.target_path
        );
        return;
    }

    {
        let current = PASTE_OBSERVER_INFO.lock().unwrap();
        if current.as_ref().is_some_and(|info| {
            !info.target_path.is_empty() && info.target_path == task_info.target_path
        }) {
            return;
        }
    }
    PASTE_OBSERVER_INFO
        .lock()
        .unwrap()
        .replace(task_info.clone());
    // The destination copy stays until the transfer finishes or fails.
    // Removing it here left the folder empty when the peer rejected the list.
    std::fs::remove_file(&task_info.source_path).ok();
    let data = ClipboardFile::FormatDataRequest {
        requested_format_id: task_info.file_descriptor_id,
    };
    if let Err(e) = send_data(task_info.conn_id as _, data) {
        log::error!("failed to ask for the pasted file list: {e}");
        remove_paste_placeholder();
        return;
    }
    expire_unanswered_paste(task_info.target_path.clone(), PASTE_LIST_WAIT);
}

/// A peer that never answers the file list request, or a session that ended
/// before it did, left the hidden placeholder in the folder for good.
const PASTE_LIST_WAIT: Duration = Duration::from_secs(30);

fn expire_unanswered_paste(target_path: String, after: Duration) {
    thread::spawn(move || {
        thread::sleep(after);
        let unanswered = PASTE_OBSERVER_INFO
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|info| info.target_path == target_path);
        if unanswered {
            log::warn!("the peer did not send the pasted file list, removing {target_path}");
            remove_paste_placeholder();
        }
    });
}

#[inline]
pub fn create_pasteboard_context() -> ResultType<Box<PasteboardContext>> {
    let pasteboard: Option<Id<NSPasteboard>> =
        unsafe { msg_send_id![NSPasteboard::class(), generalPasteboard] };
    let Some(pasteboard) = pasteboard else {
        bail!("failed to get general pasteboard");
    };
    let mut observer = PasteObserver::new();
    observer.init(handle_paste_result)?;
    let (tx, rx) = channel();
    let mut context = Box::new(PasteboardContext {
        pasteboard,
        observer: Arc::new(Mutex::new(observer)),
        tx_handle: None,
        tx_remove_file: None,
        remove_file_handle: None,
        tx_paste_task: tx,
        paste_task: Arc::new(Mutex::new(PasteTask::new(rx))),
    });
    context.init();
    Ok(context)
}

pub fn has_rustdesk_file_url_owner() -> bool {
    pasteboard_has_type(RUSTDESK_FILE_URL_OWNER_TYPE).unwrap_or(false)
}

/// Whether the pasteboard holds files this process downloaded from the peer.
/// They came from the peer, so they are not offered back to it.
pub fn has_rustdesk_downloaded_files() -> bool {
    pasteboard_has_type(RUSTDESK_DOWNLOADED_FILE_OWNER_TYPE).unwrap_or(false)
}

/// A failed marker check also withholds clipboard data until the next poll.
pub fn can_offer_pasteboard_files() -> bool {
    pasteboard_has_type(RUSTDESK_FILE_URL_OWNER_TYPE) == Some(false)
        && pasteboard_has_type(RUSTDESK_DOWNLOADED_FILE_OWNER_TYPE) == Some(false)
}

/// Whether a file URL points into the directory copied files are downloaded to.
pub fn is_downloaded_file_url(url: &str) -> bool {
    let marker = format!("/{DOWNLOAD_AHEAD_DIR}/");
    url.find(&marker)
        .map(|at| &url[at + marker.len()..])
        .and_then(|rest| rest.split('/').next())
        .map(|id| id.parse::<uuid::Uuid>().is_ok())
        .unwrap_or(false)
}

fn pasteboard_has_type(wanted: &str) -> Option<bool> {
    extern "C" {
        fn rustdesk_pasteboard_has_type(
            wanted: *const std::ffi::c_char,
            present: *mut bool,
        ) -> bool;
    }
    let wanted = std::ffi::CString::new(wanted).ok()?;
    let mut present = false;
    let _pasteboard = lock_pasteboard();
    // Both arguments are valid for the duration of this synchronous call.
    unsafe { rustdesk_pasteboard_has_type(wanted.as_ptr(), &mut present) }.then_some(present)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::unix::FileType;

    // Both pasteboard tests write to the one general pasteboard.
    static PASTEBOARD_TEST: Mutex<()> = Mutex::new(());

    #[test]
    fn an_unanswered_paste_does_not_leave_its_placeholder() {
        let _lock = PASTEBOARD_TEST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = std::env::temp_dir().join(format!("rd-paste-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let unanswered = dir.join(".rustdesk_unanswered");
        let answered = dir.join(".rustdesk_answered");
        std::fs::write(&unanswered, b"").unwrap();
        std::fs::write(&answered, b"").unwrap();

        PASTE_OBSERVER_INFO.lock().unwrap().replace(PasteObserverInfo {
            target_path: unanswered.to_string_lossy().to_string(),
            ..Default::default()
        });
        expire_unanswered_paste(
            unanswered.to_string_lossy().to_string(),
            Duration::from_millis(50),
        );
        // A list that arrived in time took the placeholder over: the wait for
        // an earlier paste leaves it alone.
        expire_unanswered_paste(
            answered.to_string_lossy().to_string(),
            Duration::from_millis(50),
        );
        std::thread::sleep(Duration::from_millis(500));
        assert!(!unanswered.exists());
        assert!(answered.exists());
        assert!(PASTE_OBSERVER_INFO.lock().unwrap().is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    fn description(name: &str, kind: FileType, size: u64) -> FileDescription {
        FileDescription {
            conn_id: 0,
            name: PathBuf::from(name),
            kind,
            atime: SystemTime::UNIX_EPOCH,
            last_modified: SystemTime::UNIX_EPOCH,
            last_metadata_changed: SystemTime::UNIX_EPOCH,
            creation_time: SystemTime::UNIX_EPOCH,
            size,
            perm: 0,
            clip_data_id: 0,
        }
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("rd-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn copied_items_are_the_top_of_the_list() {
        let temp = TempDir::new();
        std::fs::create_dir_all(temp.0.join("项目 资料/sub")).unwrap();
        std::fs::write(temp.0.join("项目 资料/sub/a.txt"), b"a").unwrap();
        std::fs::write(temp.0.join("报告 (final).docx"), b"b").unwrap();
        let files = vec![
            description("项目 资料", FileType::Directory, 0),
            description("项目 资料/sub", FileType::Directory, 0),
            description("项目 资料/sub/a.txt", FileType::File, 1),
            description("报告 (final).docx", FileType::File, 1),
            description("never-arrived.txt", FileType::File, 1),
        ];
        assert_eq!(
            top_level_paths(&temp.0, &files),
            vec![temp.0.join("项目 资料"), temp.0.join("报告 (final).docx")]
        );
    }

    #[test]
    fn each_copy_gets_an_empty_directory_and_old_ones_go() {
        let temp = TempDir::new();
        let root = temp.0.join("cache");
        let mut made = Vec::new();
        for _ in 0..(DOWNLOAD_AHEAD_KEPT + 3) {
            let dir = new_download_ahead_dir(&root).unwrap();
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
            std::fs::write(dir.join("f.txt"), b"x").unwrap();
            made.push(dir);
            // Directory times have to differ for the oldest to be the ones removed.
            thread::sleep(Duration::from_millis(20));
        }
        let left = std::fs::read_dir(&root).unwrap().count();
        // The newest one, plus the kept earlier ones as of its creation.
        assert_eq!(left, DOWNLOAD_AHEAD_KEPT + 1);
        assert!(made.last().unwrap().exists());
        assert!(!made[0].exists());
    }

    #[test]
    fn downloaded_files_are_published_under_their_own_names() {
        let _lock = PASTEBOARD_TEST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let temp = TempDir::new();
        let file = temp.0.join("报告 (final).docx");
        std::fs::write(&file, b"content").unwrap();
        let other = temp.0.join("b.png");
        std::fs::write(&other, b"png").unwrap();
        let files = vec![
            description("报告 (final).docx", FileType::File, 7),
            description("b.png", FileType::File, 3),
        ];

        DOWNLOAD_AHEAD_ACTIVE.store(true, Ordering::SeqCst);
        publish_downloaded_files(&temp.0, &files);
        assert!(!DOWNLOAD_AHEAD_ACTIVE.load(Ordering::SeqCst));

        // Ours, so the local clipboard watcher does not offer them back to the peer.
        // Not the placeholder's mark, which would have them wiped when the session ends.
        assert!(has_rustdesk_downloaded_files());
        assert!(!has_rustdesk_file_url_owner());
        let read: Vec<PathBuf> = autoreleasepool(|_| unsafe {
            let pasteboard: Option<Id<NSPasteboard>> =
                msg_send_id![NSPasteboard::class(), generalPasteboard];
            let items = pasteboard.unwrap().pasteboardItems().unwrap();
            items
                .iter()
                .filter_map(|item| item.stringForType(&NSPasteboardTypeFileURL))
                .filter_map(|text| NSURL::URLWithString(&text))
                .filter_map(|url| url.path())
                .map(|path| PathBuf::from(path.to_string()))
                .collect()
        });
        // What any other app reads back is the real file, with its real name.
        assert_eq!(read.len(), 2);
        let published = new_download_ahead_dir(&temp.0.join("cache")).unwrap();
        let url = format!("file://{}/a%20b.txt", published.to_string_lossy());
        assert!(!is_downloaded_file_url(&url));
        let root = temp.0.join(DOWNLOAD_AHEAD_DIR);
        let published = new_download_ahead_dir(&root).unwrap();
        let url = format!("file://{}/a%20b.txt", published.to_string_lossy());
        assert!(is_downloaded_file_url(&url));
        assert!(!is_downloaded_file_url("file:///Users/me/rustdesk-clipboard-files/notes/a.txt"));
        assert_eq!(read[0].file_name(), file.file_name());
        assert_eq!(std::fs::read(&read[0]).unwrap(), b"content");
        assert_eq!(read[1].file_name(), other.file_name());
    }

    #[test]
    fn ownership_check_skips_lazy_provider_until_external_read() {
        let _lock = PASTEBOARD_TEST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        struct TempFileGuard(String);
        impl Drop for TempFileGuard {
            fn drop(&mut self) {
                if let Err(e) = std::fs::remove_file(&self.0) {
                    eprintln!("failed to remove temp file {}: {e}", self.0);
                }
            }
        }

        let pasteboard: Option<Id<NSPasteboard>> =
            unsafe { msg_send_id![NSPasteboard::class(), generalPasteboard] };
        let pasteboard = pasteboard.expect("failed to get general pasteboard");
        let (tx, rx) = channel();
        let (tx_paste_task, rx_paste_task) = channel();
        let context = PasteboardContext {
            pasteboard: pasteboard.clone(),
            observer: Arc::new(Mutex::new(PasteObserver::new())),
            tx_handle: Some(ContextInfo {
                tx,
                handle: thread::spawn(|| {}),
            }),
            tx_remove_file: None,
            remove_file_handle: None,
            tx_paste_task,
            paste_task: Arc::new(Mutex::new(PasteTask::new(rx_paste_task))),
        };

        let before_count = PasteboardContext::temp_files_count();
        autoreleasepool(|_| {
            context
                .set_clipboard_item(context.tx_handle.as_ref().unwrap(), 9, 7)
                .unwrap();
        });

        assert!(has_rustdesk_file_url_owner());
        assert!(
            rx.try_recv().is_err(),
            "ownership check must not invoke lazy file-url provider"
        );
        assert_eq!(PasteboardContext::temp_files_count(), before_count);

        // AppKit fulfils the promise on the thread that reads, so the provider
        // has to take the lock again on a thread that already holds it.
        let url = {
            let _pasteboard = lock_pasteboard();
            unsafe { pasteboard.stringForType(NSPasteboardTypeFileURL) }
        }
        .expect("external read should resolve lazy file URL")
        .to_string();
        let task_info = rx
            .try_recv()
            .expect("external read should notify provider channel")
            .expect("provider should create placeholder file");
        let _guard = TempFileGuard(task_info.source_path.clone());

        assert!(url.ends_with(&task_info.source_path));
        assert!(Path::new(&task_info.source_path).exists());
    }
}
