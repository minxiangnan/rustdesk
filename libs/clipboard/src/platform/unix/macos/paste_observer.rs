use super::pasteboard_context::PasteObserverInfo;
use fsevent::{self, StreamFlags};
use hbb_common::{log, ResultType};
use std::{
    sync::{
        mpsc::{channel, Receiver, RecvTimeoutError, Sender},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

enum FseventControl {
    Start,
    Stop,
    Exit,
}

struct FseventThreadInfo {
    tx: Sender<FseventControl>,
    handle: thread::JoinHandle<()>,
}

pub struct PasteObserver {
    exit: Arc<Mutex<bool>>,
    observer_info: Arc<Mutex<Option<PasteObserverInfo>>>,
    tx_handle_fsevent_thread: Option<FseventThreadInfo>,
    handle_observer_thread: Option<thread::JoinHandle<()>>,
}

impl Drop for PasteObserver {
    fn drop(&mut self) {
        *self.exit.lock().unwrap() = true;
        if let Some(handle_observer_thread) = self.handle_observer_thread.take() {
            handle_observer_thread.join().ok();
        }
        if let Some(tx_handle_fsevent_thread) = self.tx_handle_fsevent_thread.take() {
            tx_handle_fsevent_thread.tx.send(FseventControl::Exit).ok();
            tx_handle_fsevent_thread.handle.join().ok();
        }
    }
}

impl PasteObserver {
    const OBSERVE_TIMEOUT: Duration = Duration::from_secs(30);

    pub fn new() -> Self {
        Self {
            exit: Arc::new(Mutex::new(false)),
            observer_info: Default::default(),
            tx_handle_fsevent_thread: None,
            handle_observer_thread: None,
        }
    }

    pub fn init(&mut self, cb_pasted: fn(&PasteObserverInfo) -> ()) -> ResultType<()> {
        let (tx_observer, rx_observer) = channel::<fsevent::Event>();
        let handle_observer = Self::init_thread_observer(
            self.exit.clone(),
            self.observer_info.clone(),
            rx_observer,
            cb_pasted,
        );
        self.handle_observer_thread = Some(handle_observer);
        let (tx_control, rx_control) = channel::<FseventControl>();
        let handle_fsevent = Self::init_thread_fsevent(tx_observer, rx_control);
        self.tx_handle_fsevent_thread = Some(FseventThreadInfo {
            tx: tx_control,
            handle: handle_fsevent,
        });
        Ok(())
    }

    #[inline]
    fn get_file_from_path(path: &String) -> String {
        let last_slash = path.rfind('/').or_else(|| path.rfind('\\'));
        match last_slash {
            Some(index) => path[index + 1..].to_string(),
            None => path.clone(),
        }
    }

    fn init_thread_observer(
        exit: Arc<Mutex<bool>>,
        observer_info: Arc<Mutex<Option<PasteObserverInfo>>>,
        rx_observer: Receiver<fsevent::Event>,
        cb_pasted: fn(&PasteObserverInfo) -> (),
    ) -> thread::JoinHandle<()> {
        thread::spawn(move || loop {
            match rx_observer.recv_timeout(Duration::from_millis(300)) {
                Ok(event) => {
                    if (event.flag & StreamFlags::ITEM_CREATED) != StreamFlags::NONE
                        && (event.flag & StreamFlags::ITEM_REMOVED) == StreamFlags::NONE
                        && (event.flag & StreamFlags::IS_FILE) != StreamFlags::NONE
                    {
                        let source = observer_info.lock().unwrap().as_ref().map(|x| {
                            (
                                Self::get_file_from_path(&x.source_path),
                                x.source_path.clone(),
                            )
                        });
                        if let Some((source_file, source_path)) = source {
                            let file = Self::get_file_from_path(&event.path);
                            // The whole disk is watched, so the source placeholder's own
                            // creation under /tmp arrives here too, as /private/tmp/... .
                            // It has the name being looked for but it is not a paste.
                            let is_source = event.path == source_path
                                || event.path.strip_prefix("/private") == Some(source_path.as_str());
                            if source_file == file && !is_source {
                                if let Some(observer_info) = observer_info.lock().unwrap().as_mut()
                                {
                                    observer_info.target_path = event.path.clone();
                                    cb_pasted(observer_info);
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    if *(exit.lock().unwrap()) {
                        break;
                    }
                }
            }
        })
    }

    // Finder does not tell the data provider where it wrote the file URL.
    // FSEvents on "/" sees that create on any local volume. The stream is
    // started only after a paste is offered and stops on timeout.
    fn open_observer(tx_observer: Sender<fsevent::Event>) -> Option<fsevent::FsEvent> {
        let mut root = fsevent::FsEvent::new(vec!["/".to_string()]);
        if root.observe_async(tx_observer.clone()).is_ok() {
            log::debug!("fsevent observe dir: /");
            return Some(root);
        }
        log::error!("failed to watch / for clipboard paste, falling back to the home directory");
        let home = dirs::home_dir()?;
        let home = home.to_string_lossy().into_owned();
        let mut home_evt = fsevent::FsEvent::new(vec![home.clone()]);
        if home_evt.observe_async(tx_observer).is_err() {
            log::error!("failed to watch the home directory for clipboard paste");
            return None;
        }
        log::debug!("fsevent observe dir: {}", home);
        Some(home_evt)
    }

    fn init_thread_fsevent(
        tx_observer: Sender<fsevent::Event>,
        rx_control: Receiver<FseventControl>,
    ) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            let mut fsevent = None;
            loop {
                match rx_control.recv_timeout(Self::OBSERVE_TIMEOUT) {
                    Ok(FseventControl::Start) => {
                        if fsevent.is_none() {
                            fsevent = Self::open_observer(tx_observer.clone());
                        }
                    }
                    Ok(FseventControl::Stop) | Err(RecvTimeoutError::Timeout) => {
                        let _ = fsevent.as_mut().map(|e| e.shutdown_observe());
                        fsevent = None;
                    }
                    Ok(FseventControl::Exit) | Err(RecvTimeoutError::Disconnected) => {
                        break;
                    }
                }
            }
            log::info!("fsevent thread exit");
            let _ = fsevent.as_mut().map(|e| e.shutdown_observe());
        })
    }

    pub fn start(&mut self, observer_info: PasteObserverInfo) {
        if let Some(tx_handle_fsevent_thread) = self.tx_handle_fsevent_thread.as_ref() {
            self.observer_info.lock().unwrap().replace(observer_info);
            tx_handle_fsevent_thread.tx.send(FseventControl::Start).ok();
        }
    }

    pub fn stop(&mut self) {
        if let Some(tx_handle_fsevent_thread) = &self.tx_handle_fsevent_thread {
            self.observer_info = Default::default();
            tx_handle_fsevent_thread.tx.send(FseventControl::Stop).ok();
        }
    }
}
