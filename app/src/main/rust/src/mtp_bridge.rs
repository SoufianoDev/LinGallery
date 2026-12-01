use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, Once};
use std::time::{Duration, Instant};

use crate::gvfs_mtp::{self, GvfsEntry, GvfsMtpDevice};
use crate::lin_log;
use fuser::{
    AccessFlags, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation,
    INodeNo, LockOwner, MountOption, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty,
    ReplyEntry, ReplyOpen, Request,
};
use gio::prelude::*;
use jni::objects::{JClass, JString};
use jni::sys::{jboolean, jint, jlong, jstring, JNI_FALSE, JNI_TRUE};
use jni::{JNIEnv, JavaVM};
use mtp_rs::mtp::MtpDevice;
use tokio::sync::{Notify, Semaphore};

pub const MTP_OK: jint = 0;
pub const MTP_ERR_PERMISSION: jint = 1;
pub const MTP_ERR_NO_STORAGE: jint = 2;
pub const MTP_ERR_MOUNT: jint = 3;
pub const MTP_ERR_ANDROID_NO_STORAGE: jint = 4;
pub const MTP_ERR_GENERIC: jint = -1;
pub const MTP_ERR_SAMSUNG_RESTRICTED: jint = 5;
pub const MTP_ERR_PROVIDER_UNAVAILABLE: jint = 6;
pub const MTP_ERR_TIMEOUT: jint = 7;

const TTL: Duration = Duration::from_secs(5);
const MTP_ROOT_ENUMERATION_TIMEOUT: Duration = Duration::from_secs(15);

fn is_timeout_error_message(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("timeout")
        || message.contains("timed out")
        || message.contains("timed_out")
        || message.contains("etimedout")
}
const ROOT_INO: u64 = 1;
const MAX_DEPTH: u32 = 10;
const PITS_WORKERS: usize = 2;

fn mtp_runtime() -> &'static tokio::runtime::Runtime {
    use std::sync::OnceLock;
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("MTP runtime")
    })
}

fn fuse_conf_allows_allow_other(contents: &str) -> bool {
    contents
        .lines()
        .any(|line| line.trim() == "user_allow_other")
}

fn auto_unmount_is_supported_for_current_user() -> bool {
    // fusermount permits allow_other for root without user_allow_other.
    if unsafe { libc::geteuid() } == 0 {
        return true;
    }

    std::fs::read_to_string("/etc/fuse.conf")
        .map(|contents| fuse_conf_allows_allow_other(&contents))
        .unwrap_or(false)
}

fn gallery_fuse_source(serial: &str) -> String {
    let encoded = serial
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("lingallery-{encoded}")
}

fn gallery_fuse_config(enable_auto_unmount: bool, serial: &str) -> Config {
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName(gallery_fuse_source(serial)),
        MountOption::Subtype("lingallery".to_string()),
        MountOption::RO,
        MountOption::NoExec,
    ];
    if enable_auto_unmount {
        config.mount_options.push(MountOption::AutoUnmount);
        // RootAndOwner is enforced by fuser on top of the kernel's
        // allow_other mount option. This preserves owner + root access only.
        config.acl = fuser::SessionACL::RootAndOwner;
    }
    config.n_threads = Some(4);
    config.clone_fd = false;
    config
}

const FUSE_UNMOUNT_GRACE: Duration = Duration::from_secs(2);
const FUSE_ABORT_JOIN_GRACE: Duration = Duration::from_secs(5);

fn escape_mountinfo_path(path: &Path) -> String {
    let mut escaped = String::new();
    for character in path.to_string_lossy().chars() {
        match character {
            ' ' => escaped.push_str("\\040"),
            '\\' => escaped.push_str("\\134"),
            '\t' => escaped.push_str("\\011"),
            '\n' => escaped.push_str("\\012"),
            character => escaped.push(character),
        }
    }
    escaped
}

fn parse_mountinfo_device(value: &str) -> Option<u64> {
    let (major, minor) = value.split_once(':')?;
    let major = major.parse::<u64>().ok()?;
    let minor = minor.parse::<u64>().ok()?;
    if major > 0x0fff || minor > 0x0f_ffff {
        return None;
    }

    // Linux new_encode_dev(): match the st_dev value returned by stat(2).
    Some((minor & 0xff) | (major << 8) | ((minor & 0x0f_ff00) << 12))
}

fn is_lingallery_mountinfo_entry(
    line: &str,
    expected_mount_path: &str,
    expected_source: &str,
    expected_device: u64,
) -> bool {
    let fields: Vec<&str> = line.split_whitespace().collect();
    if fields
        .get(2)
        .and_then(|value| parse_mountinfo_device(value))
        != Some(expected_device)
        || fields.get(4).copied() != Some(expected_mount_path)
    {
        return false;
    }

    let Some(separator) = fields.iter().position(|field| *field == "-") else {
        return false;
    };

    fields.get(separator + 1).copied() == Some("fuse.lingallery")
        && fields.get(separator + 2).copied() == Some(expected_source)
}

fn is_lingallery_mountinfo(
    contents: &str,
    mount_path: &Path,
    serial: &str,
    expected_device: u64,
) -> bool {
    let expected_mount_path = escape_mountinfo_path(mount_path);
    let expected_source = gallery_fuse_source(serial);
    contents.lines().any(|line| {
        is_lingallery_mountinfo_entry(
            line,
            &expected_mount_path,
            &expected_source,
            expected_device,
        )
    })
}

#[cfg(target_os = "linux")]
fn fuse_connection_id(mount_path: &Path, serial: &str) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;

    let metadata = std::fs::metadata(mount_path).ok()?;
    let device_id = metadata.dev();
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    if !is_lingallery_mountinfo(&mountinfo, mount_path, serial, device_id) {
        return None;
    }

    Some(device_id)
}

fn parse_fuse_waiting_count(value: &str) -> Option<usize> {
    value.trim().parse::<usize>().ok()
}

#[cfg(target_os = "linux")]
fn abort_stalled_fuse_connection(connection_id: u64, serial: &str) -> bool {
    let connection = connection_id.to_string();
    let roots = [
        PathBuf::from("/sys/fs/fuse/connections"),
        PathBuf::from("/proc/fs/fuse/connections"),
    ];

    for root in roots {
        let directory = root.join(&connection);
        let waiting_path = directory.join("waiting");
        let abort_path = directory.join("abort");

        let waiting = match std::fs::read_to_string(&waiting_path)
            .ok()
            .and_then(|value| parse_fuse_waiting_count(&value))
        {
            Some(waiting) => waiting,
            None => continue,
        };

        if waiting == 0 {
            return false;
        }

        match std::fs::write(&abort_path, b"1") {
            Ok(()) => {
                lin_log!(
                    crate::lin_logger::LEVEL_ERROR,
                    "mtp_bridge",
                    "Aborted stalled FUSE connection {} for {} after {} requests remained pending",
                    connection,
                    serial,
                    waiting
                );
                return true;
            }
            Err(error) => {
                lin_log!(
                    crate::lin_logger::LEVEL_ERROR,
                    "mtp_bridge",
                    "Could not abort stalled FUSE connection {} for {}: {}",
                    connection,
                    serial,
                    error
                );
            }
        }
    }

    false
}

fn unmount_gallery_session(
    session: Option<fuser::BackgroundSession>,
    mount_path: &Path,
    serial: &str,
) -> bool {
    let Some(session) = session else {
        return true;
    };

    #[cfg(target_os = "linux")]
    let connection_id = fuse_connection_id(mount_path, serial);

    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let result = session.umount_and_join().map_err(|error| error.to_string());
        let _ = sender.send(result);
    });

    match receiver.recv_timeout(FUSE_UNMOUNT_GRACE) {
        Ok(Ok(())) => {
            lin_log!(
                crate::lin_logger::LEVEL_INFO,
                "mtp_bridge",
                "FUSE session unmounted and joined for {}",
                serial
            );
            true
        }
        Ok(Err(error)) => {
            lin_log!(
                crate::lin_logger::LEVEL_ERROR,
                "mtp_bridge",
                "FUSE session could not be fully unmounted for {}: {}",
                serial,
                error
            );
            false
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            lin_log!(
                crate::lin_logger::LEVEL_ERROR,
                "mtp_bridge",
                "FUSE unmount worker exited without a result for {}",
                serial
            );
            false
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            lin_log!(
                crate::lin_logger::LEVEL_WARN,
                "mtp_bridge",
                "FUSE session teardown is still waiting for {} after {} ms",
                serial,
                FUSE_UNMOUNT_GRACE.as_millis()
            );

            #[cfg(target_os = "linux")]
            let aborted = connection_id
                .map(|id| abort_stalled_fuse_connection(id, serial))
                .unwrap_or(false);

            #[cfg(not(target_os = "linux"))]
            let aborted = false;

            if !aborted {
                lin_log!(
                    crate::lin_logger::LEVEL_WARN,
                    "mtp_bridge",
                    "No matching stalled FUSE connection could be aborted for {}",
                    serial
                );
            }

            match receiver.recv_timeout(FUSE_ABORT_JOIN_GRACE) {
                Ok(Ok(())) => {
                    lin_log!(
                        crate::lin_logger::LEVEL_INFO,
                        "mtp_bridge",
                        "FUSE session teardown completed for {} after the fallback wait",
                        serial
                    );
                    true
                }
                Ok(Err(error)) => {
                    lin_log!(
                        crate::lin_logger::LEVEL_ERROR,
                        "mtp_bridge",
                        "FUSE session teardown failed for {} after fallback: {}",
                        serial,
                        error
                    );
                    false
                }
                Err(_) => {
                    lin_log!(
                        crate::lin_logger::LEVEL_ERROR,
                        "mtp_bridge",
                        "FUSE session for {} did not stop within the fallback window",
                        serial
                    );
                    false
                }
            }
        }
    }
}

struct MountTransactionLease {
    serial: String,
}

impl Drop for MountTransactionLease {
    fn drop(&mut self) {
        ACTIVE_MOUNT_TRANSACTIONS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.serial);
    }
}

fn begin_mount_transaction(serial: &str) -> Option<Arc<MountTransactionLease>> {
    let mut active = ACTIVE_MOUNT_TRANSACTIONS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if !active.insert(serial.to_string()) {
        return None;
    }

    Some(Arc::new(MountTransactionLease {
        serial: serial.to_string(),
    }))
}

pub(crate) fn has_active_mount_transaction(serial: &str) -> bool {
    ACTIVE_MOUNT_TRANSACTIONS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .contains(serial)
}

pub fn cancel_device_io(serial: &str) {
    cancel_device_io_for_serial(serial, false);
}

fn cancel_device_io_for_serial(serial: &str, remove_tracking: bool) {
    let cancelled = {
        let mut flags = CANCEL_FLAGS.lock().unwrap();
        if remove_tracking {
            flags.remove(serial)
        } else {
            flags.get(serial).cloned()
        }
    };
    if let Some(cancelled) = cancelled {
        cancelled.store(true, Ordering::Relaxed);
    }

    let cancellable = {
        let mut cancellables = GIO_CANCELLABLES.lock().unwrap();
        if remove_tracking {
            cancellables.remove(serial)
        } else {
            cancellables.get(serial).cloned()
        }
    };
    if let Some(cancellable) = cancellable {
        if let Err(error) = gvfs_mtp::cancel_on_default_context(&cancellable) {
            lin_log!(
                crate::lin_logger::LEVEL_ERROR,
                "mtp_bridge",
                "Could not queue GVFS cancellation for {}: {}",
                serial,
                error
            );
        }
    }
}

fn fuse_unmount_lock(serial: &str) -> Arc<Mutex<()>> {
    let mut locks = FUSE_UNMOUNT_LOCKS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    Arc::clone(
        locks
            .entry(serial.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

pub fn unmount_device(serial: &str) -> bool {
    // Serialize all teardown entry points for a device. A disconnect callback
    // and application shutdown can race; the second caller must wait for the
    // first teardown instead of mistaking an already-removed map entry for a
    // completed unmount.
    let unmount_lock = fuse_unmount_lock(serial);
    let _guard = unmount_lock
        .lock()
        .unwrap_or_else(|error| error.into_inner());

    cancel_device_io_for_serial(serial, true);

    let entry = MOUNTS.lock().unwrap().remove(serial);
    let result = match entry {
        Some(mount) => unmount_gallery_session(mount._session, &mount.mount_path, serial),
        None => FUSE_UNMOUNT_RESULTS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(serial)
            .copied()
            .unwrap_or(true),
    };

    FUSE_UNMOUNT_RESULTS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(serial.to_string(), result);
    result
}

fn mtp_io_sem() -> &'static Arc<Semaphore> {
    use std::sync::OnceLock;
    static SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| Arc::new(Semaphore::new(4)))
}

fn spawn_mtp_blocking<F, T>(
    permit: tokio::sync::OwnedSemaphorePermit,
    operation: F,
) -> tokio::task::JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        operation()
    })
}

#[derive(Clone)]
struct InodeEntry {
    parent_ino: u64,
    name: String,
    uri: Option<String>,
    is_dir: bool,
    size: u64,
    mtime: u64,
}

struct InodeManager {
    next_ino: u64,
    entries: HashMap<u64, InodeEntry>,
    children: HashMap<u64, Vec<(String, u64)>>,
}

impl InodeManager {
    fn new() -> Self {
        let mut entries = HashMap::new();
        let mut children = HashMap::new();
        entries.insert(
            ROOT_INO,
            InodeEntry {
                parent_ino: 0,
                name: String::new(),
                uri: None,
                is_dir: true,
                size: 0,
                mtime: 0,
            },
        );
        children.insert(ROOT_INO, Vec::new());
        Self {
            next_ino: ROOT_INO + 1,
            entries,
            children,
        }
    }

    fn alloc(&mut self) -> u64 {
        let ino = self.next_ino;
        self.next_ino += 1;
        ino
    }

    fn get(&self, ino: u64) -> Option<InodeEntry> {
        self.entries.get(&ino).cloned()
    }

    fn add_storage(&mut self, name: &str) -> u64 {
        let ino = self.alloc();
        self.entries.insert(
            ino,
            InodeEntry {
                parent_ino: ROOT_INO,
                name: name.to_string(),
                uri: None,
                is_dir: true,
                size: 0,
                mtime: 0,
            },
        );
        self.children
            .get_mut(&ROOT_INO)
            .expect("root inode")
            .push((name.to_string(), ino));
        self.children.insert(ino, Vec::new());
        ino
    }

    fn add_object(
        &mut self,
        parent_ino: u64,
        name: &str,
        uri: Option<String>,
        is_dir: bool,
        size: u64,
        mtime: u64,
    ) -> u64 {
        let ino = self.alloc();
        self.entries.insert(
            ino,
            InodeEntry {
                parent_ino,
                name: name.to_string(),
                uri,
                is_dir,
                size,
                mtime,
            },
        );
        self.children
            .get_mut(&parent_ino)
            .expect("parent inode")
            .push((name.to_string(), ino));
        if is_dir {
            self.children.insert(ino, Vec::new());
        }
        ino
    }

    fn children_of(&self, ino: u64) -> Vec<(String, u64)> {
        self.children.get(&ino).cloned().unwrap_or_default()
    }

    fn storage_ino(&self, name: &str) -> Option<u64> {
        self.children_of(ROOT_INO)
            .into_iter()
            .find(|(storage_name, _)| storage_name == name)
            .map(|(_, ino)| ino)
    }
}

#[derive(Clone, Debug)]
struct ImageRecord {
    uri: String,
    filename: String,
    size: u64,
    mtime: u64,
    virtual_path: PathBuf,
}

pub struct SharedFsState {
    inodes: Mutex<InodeManager>,
}

impl SharedFsState {
    fn new(storages: &[GvfsEntry]) -> Self {
        let mut inodes = InodeManager::new();
        for storage in storages.iter().filter(|entry| entry.is_dir) {
            inodes.add_storage(&storage.name);
        }
        Self {
            inodes: Mutex::new(inodes),
        }
    }

    fn add_records(&self, records: &[ImageRecord], mount_path: &Path) {
        let mut inodes = self.inodes.lock().unwrap();
        for record in records {
            let Ok(relative) = record.virtual_path.strip_prefix(mount_path) else {
                continue;
            };
            let segments: Vec<String> = relative
                .components()
                .filter_map(|component| match component {
                    std::path::Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect();
            if segments.len() < 2 {
                continue;
            }

            let Some(mut current) = inodes.storage_ino(&segments[0]) else {
                continue;
            };
            for (index, segment) in segments.iter().enumerate().skip(1) {
                let is_file = index == segments.len() - 1;
                let existing = inodes
                    .children_of(current)
                    .into_iter()
                    .find(|(name, _)| name == segment)
                    .map(|(_, ino)| ino);
                if let Some(ino) = existing {
                    current = ino;
                } else if is_file {
                    inodes.add_object(
                        current,
                        segment,
                        Some(record.uri.clone()),
                        false,
                        record.size,
                        record.mtime,
                    );
                } else {
                    current = inodes.add_object(current, segment, None, true, 0, 0);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum IndexState {
    Building,
    Ready,
    Failed,
}

impl IndexState {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Building => "IndexBuilding",
            Self::Ready => "IndexReady",
            Self::Failed => "IndexFailed",
        }
    }
}

struct LazyGalleryFsInner {
    mount_path: PathBuf,
    shared: Arc<SharedFsState>,
    cancellable: gio::Cancellable,
}

pub struct LazyGalleryFs {
    inner: Arc<LazyGalleryFsInner>,
}

impl LazyGalleryFs {
    fn new_empty(
        mount_path: PathBuf,
        storages: &[GvfsEntry],
        cancellable: gio::Cancellable,
    ) -> Self {
        Self {
            inner: Arc::new(LazyGalleryFsInner {
                mount_path,
                shared: Arc::new(SharedFsState::new(storages)),
                cancellable,
            }),
        }
    }

    fn file_attr(&self, entry: &InodeEntry, ino: u64) -> FileAttr {
        FileAttr {
            ino: INodeNo(ino),
            size: entry.size,
            blocks: if entry.size > 0 {
                entry.size / 512 + 1
            } else {
                0
            },
            atime: std::time::UNIX_EPOCH,
            mtime: if entry.mtime > 0 {
                std::time::UNIX_EPOCH + Duration::from_millis(entry.mtime)
            } else {
                std::time::UNIX_EPOCH
            },
            ctime: std::time::UNIX_EPOCH,
            crtime: std::time::UNIX_EPOCH,
            kind: if entry.is_dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: if entry.is_dir { 0o755 } else { 0o644 },
            nlink: 1,
            uid: 1000,
            gid: 1000,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }
}

#[derive(Clone)]
struct StorageRoot {
    name: String,
    uri: String,
}

#[derive(Clone)]
struct WorkItem {
    uri: String,
    depth: u32,
    name: String,
    path: PathBuf,
    restrict_children_to_media: bool,
}

pub struct MountEntry {
    pub _session: Option<fuser::BackgroundSession>,
    pub mount_path: PathBuf,
    pub device_name: String,
    pub image_index_tsv: String,
    pub image_count: usize,
    pub index_state: IndexState,
}

pub static JAVA_VM: std::sync::LazyLock<Mutex<Option<Arc<JavaVM>>>> =
    std::sync::LazyLock::new(|| Mutex::new(None));

pub static MOUNTS: std::sync::LazyLock<Mutex<HashMap<String, MountEntry>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

static FUSE_UNMOUNT_LOCKS: std::sync::LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

static FUSE_UNMOUNT_RESULTS: std::sync::LazyLock<Mutex<HashMap<String, bool>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

static CANCEL_FLAGS: std::sync::LazyLock<Mutex<HashMap<String, Arc<AtomicBool>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

static GIO_CANCELLABLES: std::sync::LazyLock<Mutex<HashMap<String, gio::Cancellable>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

static ACTIVE_MOUNT_TRANSACTIONS: std::sync::LazyLock<Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

static TRACING_INIT: Once = Once::new();

fn is_skipped_folder(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.starts_with('.') || matches!(lower.as_str(), "music" | "documents" | "movies")
}

fn should_enqueue_folder(parent_restricts_to_media: bool, child_name: &str) -> bool {
    if parent_restricts_to_media {
        child_name.eq_ignore_ascii_case("media")
    } else {
        !is_skipped_folder(child_name)
    }
}

fn is_supported_image(entry: &GvfsEntry) -> bool {
    if entry.is_dir {
        return false;
    }
    let extension = Path::new(&entry.name)
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    entry.content_type.starts_with("image/")
        || matches!(
            extension.as_str(),
            "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "bmp"
                | "tiff"
                | "tif"
                | "svg"
                | "heic"
                | "heif"
                | "avif"
                | "gif"
                | "dng"
                | "cr2"
                | "cr3"
                | "nef"
                | "arw"
                | "orf"
                | "rw2"
                | "raf"
        )
}

fn record_for_entry(entry: &GvfsEntry, virtual_path: PathBuf) -> ImageRecord {
    ImageRecord {
        uri: entry.uri.clone(),
        filename: entry.name.clone(),
        size: entry.size,
        mtime: entry.modified_ms,
        virtual_path,
    }
}

fn encode_image_records(records: &[ImageRecord]) -> String {
    let mut out = String::new();
    for record in records {
        out.push_str(&record.virtual_path.to_string_lossy());
        out.push('\t');
        out.push_str(&record.size.to_string());
        out.push('\t');
        out.push_str(&record.mtime.to_string());
        out.push('\t');
        out.push_str(&record.filename);
        out.push('\t');
        let extension = Path::new(&record.filename)
            .extension()
            .and_then(OsStr::to_str)
            .map(|value| format!(".{}", value.to_ascii_lowercase()))
            .unwrap_or_default();
        out.push_str(&extension);
        out.push('\n');
    }
    out
}

type DirectoryFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<GvfsEntry>, String>> + Send + 'a>>;

trait DirectoryProvider: Send + Sync {
    fn enumerate(&self, uri: String, cancellable: gio::Cancellable) -> DirectoryFuture<'_>;
}

struct GvfsProvider {
    mount_transaction: Option<Arc<MountTransactionLease>>,
}

impl DirectoryProvider for GvfsProvider {
    fn enumerate(&self, uri: String, cancellable: gio::Cancellable) -> DirectoryFuture<'_> {
        let mount_transaction = self.mount_transaction.clone();
        Box::pin(async move {
            let permit = Arc::clone(mtp_io_sem())
                .acquire_owned()
                .await
                .map_err(|error| format!("MTP I/O limiter closed: {error}"))?;
            spawn_mtp_blocking(permit, move || {
                let _mount_transaction = mount_transaction;
                gvfs_mtp::enumerate_children(&uri, &cancellable)
            })
            .await
            .map_err(|error| format!("GIO worker failed: {error}"))?
            .map_err(|error| error.to_string())
        })
    }
}

async fn enumerate_directory(
    provider: &dyn DirectoryProvider,
    uri: String,
    cancellable: gio::Cancellable,
) -> Result<Vec<GvfsEntry>, String> {
    let started = Instant::now();
    let result = provider.enumerate(uri.clone(), cancellable).await;
    let elapsed = started.elapsed();

    if elapsed >= Duration::from_millis(250) {
        let entry_count = result.as_ref().map(|entries| entries.len()).unwrap_or(0);
        lin_log!(
            crate::lin_logger::LEVEL_DEBUG,
            "mtp_bridge",
            "GVFS directory enumeration took {} ({} entries): {}",
            crate::lin_logger::format_duration(elapsed.as_millis() as u64),
            entry_count,
            uri
        );
    }

    result
}
async fn pits_index_storage(
    provider: Arc<dyn DirectoryProvider>,
    storage: &StorageRoot,
    mount_path: &Path,
    cancellable: gio::Cancellable,
    cancelled: Arc<AtomicBool>,
    progress_offset: usize,
    on_progress: &(dyn Fn(usize) + Sync),
    on_batch: &(dyn Fn(&[ImageRecord], usize) + Sync),
) -> Result<Vec<ImageRecord>, String> {
    let root_entries =
        enumerate_directory(provider.as_ref(), storage.uri.clone(), cancellable.clone()).await?;
    if cancelled.load(Ordering::Relaxed) || cancellable.is_cancelled() {
        return Ok(Vec::new());
    }

    let mut records = Vec::new();
    let mut queue = VecDeque::new();
    let mut visited = HashSet::new();
    let mut seen_images = HashSet::new();

    for entry in &root_entries {
        if entry.is_dir {
            if !is_skipped_folder(&entry.name) && visited.insert(entry.uri.clone()) {
                queue.push_back(WorkItem {
                    uri: entry.uri.clone(),
                    depth: 1,
                    name: entry.name.clone(),
                    path: mount_path.join(&storage.name).join(&entry.name),
                    restrict_children_to_media: entry.name.eq_ignore_ascii_case("android"),
                });
            }
        } else if is_supported_image(entry) && seen_images.insert(entry.uri.clone()) {
            records.push(record_for_entry(
                entry,
                mount_path.join(&storage.name).join(&entry.name),
            ));
        }
    }

    let mut cumulative = progress_offset + records.len();
    if !records.is_empty() {
        on_batch(&records, cumulative);
        on_progress(cumulative);
    }
    let root_image_count = records.len();

    let queue = Arc::new(Mutex::new(queue));
    let notify = Arc::new(Notify::new());
    let active_workers = Arc::new(AtomicUsize::new(0));
    let visited = Arc::new(Mutex::new(visited));
    let seen_images = Arc::new(Mutex::new(seen_images));
    let found_records = Arc::new(Mutex::new(Vec::<ImageRecord>::new()));
    let callback_lock = Arc::new(Mutex::new(()));
    let mut workers = Vec::with_capacity(PITS_WORKERS);

    for worker_id in 0..PITS_WORKERS {
        let queue = Arc::clone(&queue);
        let notify = Arc::clone(&notify);
        let active_workers = Arc::clone(&active_workers);
        let visited = Arc::clone(&visited);
        let seen_images = Arc::clone(&seen_images);
        let found_records = Arc::clone(&found_records);
        let callback_lock = Arc::clone(&callback_lock);
        let cancellable = cancellable.clone();
        let cancelled = Arc::clone(&cancelled);
        let provider = Arc::clone(&provider);
        let mount_path = mount_path.to_path_buf();

        workers.push(async move {
            loop {
                if cancelled.load(Ordering::Relaxed) || cancellable.is_cancelled() {
                    break;
                }

                let notified = notify.notified();
                let item = {
                    let mut pending = queue.lock().unwrap();
                    if let Some(item) = pending.pop_front() {
                        active_workers.fetch_add(1, Ordering::Relaxed);
                        Some(item)
                    } else if active_workers.load(Ordering::Relaxed) == 0 {
                        break;
                    } else {
                        None
                    }
                };

                let Some(item) = item else {
                    notified.await;
                    continue;
                };

                if item.depth <= MAX_DEPTH {
                    let children = enumerate_directory(
                        provider.as_ref(),
                        item.uri.clone(),
                        cancellable.clone(),
                    )
                    .await;
                    match children {
                        Ok(children) => {
                            let has_nomedia = children.iter().any(|entry| entry.name == ".nomedia");
                            if !has_nomedia {
                                let mut folder_batch = Vec::new();
                                for child in &children {
                                    if cancelled.load(Ordering::Relaxed)
                                        || cancellable.is_cancelled()
                                    {
                                        break;
                                    }
                                    if is_supported_image(child) {
                                        let is_new =
                                            seen_images.lock().unwrap().insert(child.uri.clone());
                                        if is_new {
                                            folder_batch.push(record_for_entry(
                                                child,
                                                item.path.join(&child.name),
                                            ));
                                        }
                                    }
                                }

                                if !folder_batch.is_empty() {
                                    let _callback_guard = callback_lock.lock().unwrap();
                                    let count = {
                                        let mut all = found_records.lock().unwrap();
                                        all.extend(folder_batch.iter().cloned());
                                        progress_offset + all.len() + root_image_count
                                    };
                                    on_batch(&folder_batch, count);
                                    on_progress(count);
                                }

                                let mut pending = queue.lock().unwrap();
                                for child in &children {
                                    if !child.is_dir || child.name == ".nomedia" {
                                        continue;
                                    }
                                    if should_enqueue_folder(
                                        item.restrict_children_to_media,
                                        &child.name,
                                    ) && item.depth < MAX_DEPTH
                                    {
                                        let is_new =
                                            visited.lock().unwrap().insert(child.uri.clone());
                                        if is_new {
                                            pending.push_back(WorkItem {
                                                uri: child.uri.clone(),
                                                depth: item.depth + 1,
                                                name: child.name.clone(),
                                                path: item.path.join(&child.name),
                                                restrict_children_to_media: false,
                                            });
                                        }
                                    }
                                }
                                drop(pending);
                            }
                        }
                        Err(error) => {
                            if !cancelled.load(Ordering::Relaxed) && !cancellable.is_cancelled() {
                                lin_log!(
                                    crate::lin_logger::LEVEL_WARN,
                                    "mtp_bridge",
                                    "PITS worker {} skipped '{}': {}",
                                    worker_id,
                                    item.name,
                                    error
                                );
                            }
                        }
                    }
                }

                active_workers.fetch_sub(1, Ordering::Relaxed);
                notify.notify_one();
            }
        });
    }

    futures::future::join_all(workers).await;
    records.extend(found_records.lock().unwrap().iter().cloned());
    records.sort_by(|left, right| right.mtime.cmp(&left.mtime).then(left.uri.cmp(&right.uri)));
    records.dedup_by(|left, right| left.uri == right.uri);

    lin_log!(
        crate::lin_logger::LEVEL_DEBUG,
        "mtp_bridge",
        "PITS storage '{}' completed: {} images, {} visited directories",
        storage.name,
        records.len(),
        visited.lock().unwrap().len()
    );
    Ok(records)
}

fn indexing_thread(
    storages: Vec<StorageRoot>,
    mount_path: PathBuf,
    serial: String,
    device_name: String,
    fuse_tx: mpsc::SyncSender<Vec<ImageRecord>>,
    cancelled: Arc<AtomicBool>,
    cancellable: gio::Cancellable,
    vm: Option<Arc<JavaVM>>,
) {
    mtp_runtime().block_on(async {
        let start = Instant::now();
        let mut all_records = Vec::new();

        let on_progress = |count: usize| {
            if let Some(ref vm) = vm {
                let _ = with_jni_env(vm, |env| {
                    notify_indexing_progress(env, &serial, count);
                    Ok(())
                });
            }
        };

        let on_batch = |batch: &[ImageRecord], cumulative: usize| {
            if cancelled.load(Ordering::Relaxed) || cancellable.is_cancelled() {
                return;
            }
            let _ = fuse_tx.send(batch.to_vec());
            if let Some(ref vm) = vm {
                let batch_tsv = encode_image_records(batch);
                let _ = with_jni_env(vm, |env| {
                    notify_indexing_batch(env, &serial, cumulative, &batch_tsv);
                    Ok(())
                });
            }
        };

        for storage in &storages {
            if cancelled.load(Ordering::Relaxed) || cancellable.is_cancelled() {
                break;
            }
            let offset = all_records.len();
            match pits_index_storage(
                Arc::new(GvfsProvider {
                    mount_transaction: None,
                }),
                storage,
                &mount_path,
                cancellable.clone(),
                Arc::clone(&cancelled),
                offset,
                &on_progress,
                &on_batch,
            )
            .await
            {
                Ok(records) => all_records.extend(records),
                Err(error) => {
                    lin_log!(
                        crate::lin_logger::LEVEL_ERROR,
                        "mtp_bridge",
                        "PITS failed for storage '{}': {}",
                        storage.name,
                        error
                    );
                    let mut mounts = MOUNTS.lock().unwrap();
                    if let Some(entry) = mounts.get_mut(&serial) {
                        entry.index_state = IndexState::Failed;
                    }
                    drop(mounts);
                    if let Some(ref vm) = vm {
                        let _ = with_jni_env(vm, |env| {
                            notify_indexing_failed(env, &serial, &error);
                            Ok(())
                        });
                    }
                    return;
                }
            }
        }

        if cancelled.load(Ordering::Relaxed) || cancellable.is_cancelled() {
            lin_log!(
                crate::lin_logger::LEVEL_WARN,
                "mtp_bridge",
                "Indexing cancelled for {}",
                serial
            );
            return;
        }

        all_records
            .sort_by(|left, right| right.mtime.cmp(&left.mtime).then(left.uri.cmp(&right.uri)));
        all_records.dedup_by(|left, right| left.uri == right.uri);

        let final_tsv = encode_image_records(&all_records);
        let elapsed = start.elapsed().as_millis();
        let count = all_records.len();
        let restricted = count == 0 && device_name.to_lowercase().contains("samsung");

        lin_log!(
            crate::lin_logger::LEVEL_INFO,
            "mtp_bridge",
            "Indexing complete for {}: {} images in {} (restricted={})",
            serial,
            count,
            crate::lin_logger::format_duration(elapsed as u64),
            restricted
        );

        let mut mounts = MOUNTS.lock().unwrap();
        if let Some(entry) = mounts.get_mut(&serial) {
            entry.image_index_tsv = final_tsv;
            entry.image_count = count;
            entry.index_state = IndexState::Ready;
        }
        drop(mounts);

        if let Some(ref vm) = vm {
            let _ = with_jni_env(vm, |env| {
                notify_indexing_ready(
                    env,
                    &serial,
                    count,
                    elapsed.try_into().unwrap_or(0),
                    restricted,
                );
                Ok(())
            });
        }
    });
}

impl Filesystem for LazyGalleryFs {
    fn access(&self, _req: &Request, _ino: INodeNo, _mask: AccessFlags, reply: ReplyEmpty) {
        reply.ok();
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let Some(name) = name.to_str() else {
            return reply.error(Errno::ENOENT);
        };
        let inodes = self.inner.shared.inodes.lock().unwrap();
        for (child_name, child_ino) in inodes.children_of(parent.0) {
            if child_name == name {
                if let Some(entry) = inodes.get(child_ino) {
                    let attr = self.file_attr(&entry, child_ino);
                    return reply.entry(&TTL, &attr, Generation(0));
                }
            }
        }
        reply.error(Errno::ENOENT)
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let inodes = self.inner.shared.inodes.lock().unwrap();
        match inodes.get(ino.0) {
            Some(entry) => {
                let attr = self.file_attr(&entry, ino.0);
                reply.attr(&TTL, &attr)
            }
            None => reply.error(Errno::ENOENT),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let current = ino.0;
        if offset == 0 && reply.add(INodeNo(current), 1, FileType::Directory, ".") {
            reply.ok();
            return;
        }
        if offset <= 1 && current != ROOT_INO {
            let parent = self
                .inner
                .shared
                .inodes
                .lock()
                .unwrap()
                .get(current)
                .map(|entry| entry.parent_ino)
                .unwrap_or(ROOT_INO);
            if reply.add(INodeNo(parent), 2, FileType::Directory, "..") {
                reply.ok();
                return;
            }
        }

        let inodes = self.inner.shared.inodes.lock().unwrap();
        for (index, (name, child_ino)) in inodes.children_of(current).iter().enumerate() {
            let next_offset = index as u64 + 3;
            if next_offset <= offset {
                continue;
            }
            if let Some(entry) = inodes.get(*child_ino) {
                let kind = if entry.is_dir {
                    FileType::Directory
                } else {
                    FileType::RegularFile
                };
                if reply.add(INodeNo(*child_ino), next_offset, kind, name) {
                    break;
                }
            }
        }
        reply.ok()
    }

    fn open(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let inodes = self.inner.shared.inodes.lock().unwrap();
        match inodes.get(ino.0) {
            Some(entry) if !entry.is_dir && entry.uri.is_some() => {
                reply.opened(FileHandle(ino.0), FopenFlags::empty())
            }
            _ => reply.error(Errno::EISDIR),
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let entry = self.inner.shared.inodes.lock().unwrap().get(ino.0);
        let Some(entry) = entry else {
            return reply.error(Errno::ENOENT);
        };
        if entry.is_dir {
            return reply.error(Errno::EISDIR);
        }
        let Some(uri) = entry.uri else {
            return reply.error(Errno::EIO);
        };
        if offset >= entry.size {
            return reply.data(&[]);
        }

        let length = (entry.size - offset).min(u64::from(size)) as usize;
        let cancellable = self.inner.cancellable.clone();
        mtp_runtime().spawn(async move {
            let permit = match tokio::time::timeout(
                Duration::from_secs(30),
                Arc::clone(mtp_io_sem()).acquire_owned(),
            )
            .await
            {
                Ok(Ok(permit)) => permit,
                _ => return reply.error(Errno::ETIMEDOUT),
            };
            let started = Instant::now();
            let result = spawn_mtp_blocking(permit, move || {
                gvfs_mtp::read_range(&uri, offset, length, &cancellable)
            })
            .await;

            match result {
                Ok(Ok(data)) => {
                    let elapsed = started.elapsed();
                    if elapsed > Duration::from_secs(5) {
                        lin_log!(
                            crate::lin_logger::LEVEL_WARN,
                            "mtp_bridge",
                            "slow GVFS read: {}",
                            crate::lin_logger::format_duration(elapsed.as_millis() as u64)
                        );
                    }
                    reply.data(&data);
                }
                _ => reply.error(Errno::EIO),
            }
        });
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        reply.ok()
    }
}

#[no_mangle]
pub extern "system" fn Java_com_soufianodev_lingallery_native_mtp_NativeMtpBridge_nativeInit(
    env: JNIEnv,
    _class: JClass,
) {
    TRACING_INIT.call_once(|| {
        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
            )
            .init();
    });
    if let Ok(vm) = env.get_java_vm() {
        let mut stored = JAVA_VM.lock().unwrap();
        if stored.is_none() {
            *stored = Some(Arc::new(vm));
        }
    }
    crate::device_watcher::start_device_watcher();
}

#[no_mangle]
pub extern "system" fn Java_com_soufianodev_lingallery_native_mtp_NativeMtpBridge_nativeMtpSetBufferedMode(
    _env: JNIEnv,
    _class: JClass,
    enabled: jboolean,
) {
    crate::lin_logger::set_buffered(enabled != JNI_FALSE);
}

#[no_mangle]
pub extern "system" fn Java_com_soufianodev_lingallery_native_LinLogger_nativeSetFileLogging(
    _env: JNIEnv,
    _class: JClass,
    enabled: jboolean,
) {
    crate::lin_logger::set_file_logging(enabled != JNI_FALSE);
}

#[no_mangle]
pub extern "system" fn Java_com_soufianodev_lingallery_native_mtp_NativeMtpBridge_nativeListDevices(
    mut env: JNIEnv,
    _class: JClass,
) -> jstring {
    let json = match MtpDevice::list_devices() {
        Ok(devices) => serde_json::Value::Array(
            devices
                .iter()
                .map(|device| {
                    serde_json::json!({
                        "serial": device.serial_number.as_deref().unwrap_or(""),
                        "manufacturer": device.manufacturer.as_deref().unwrap_or(""),
                        "model": device.product.as_deref().unwrap_or(""),
                        "vid": device.vendor_id,
                        "pid": device.product_id,
                        "location_id": device.location_id,
                    })
                })
                .collect(),
        )
        .to_string(),
        Err(_) => "[]".to_string(),
    };
    env.new_string(json).unwrap_or_default().into_raw()
}

#[no_mangle]
pub extern "system" fn Java_com_soufianodev_lingallery_native_mtp_NativeMtpBridge_nativeListIndexedImages(
    mut env: JNIEnv,
    _class: JClass,
    serial_jstr: JString,
) -> jstring {
    let serial: String = match env.get_string(&serial_jstr) {
        Ok(value) => value.into(),
        Err(_) => return env.new_string("").unwrap_or_default().into_raw(),
    };
    let index = MOUNTS
        .lock()
        .unwrap()
        .get(&serial)
        .map(|entry| entry.image_index_tsv.clone())
        .unwrap_or_default();
    env.new_string(index).unwrap_or_default().into_raw()
}

#[no_mangle]
pub extern "system" fn Java_com_soufianodev_lingallery_native_mtp_NativeMtpBridge_nativeGetIndexMetrics(
    mut env: JNIEnv,
    _class: JClass,
    serial_jstr: JString,
) -> jstring {
    let serial: String = match env.get_string(&serial_jstr) {
        Ok(value) => value.into(),
        Err(_) => return env.new_string("").unwrap_or_default().into_raw(),
    };
    let json = match MOUNTS.lock().unwrap().get(&serial) {
        Some(entry) => serde_json::json!({
            "indexed_images": entry.image_count,
            "index_state": entry.index_state.as_str(),
        })
        .to_string(),
        None => String::new(),
    };
    env.new_string(json).unwrap_or_default().into_raw()
}

#[no_mangle]
pub extern "system" fn Java_com_soufianodev_lingallery_native_mtp_NativeMtpBridge_nativeGetMountInfo(
    mut env: JNIEnv,
    _class: JClass,
    serial_jstr: JString,
) -> jstring {
    let serial: String = match env.get_string(&serial_jstr) {
        Ok(value) => value.into(),
        Err(_) => return env.new_string("{}").unwrap_or_default().into_raw(),
    };
    let json = match MOUNTS.lock().unwrap().get(&serial) {
        Some(entry) => serde_json::json!({
            "device_name": entry.device_name,
            "state": entry.index_state.as_str(),
            "image_count": entry.image_count,
        })
        .to_string(),
        None => "{}".to_string(),
    };
    env.new_string(json).unwrap_or_default().into_raw()
}

#[no_mangle]
pub extern "system" fn Java_com_soufianodev_lingallery_native_mtp_NativeMtpBridge_nativeProbeDevice(
    mut env: JNIEnv,
    _class: JClass,
    serial_jstr: JString,
) -> jint {
    let serial: String = match env.get_string(&serial_jstr) {
        Ok(value) => value.into(),
        Err(_) => return MTP_ERR_GENERIC,
    };

    mtp_runtime().block_on(async {
        match GvfsMtpDevice::discover(&serial).await {
            Ok(provider) => {
                lin_log!(
                    crate::lin_logger::LEVEL_DEBUG,
                    "mtp_bridge",
                    "Found active GVFS MTP provider '{}' for {}",
                    provider.host,
                    serial
                );
                MTP_OK
            }
            Err(error) => {
                lin_log!(
                    crate::lin_logger::LEVEL_WARN,
                    "mtp_bridge",
                    "No shared GVFS mount for {}: {}",
                    serial,
                    error
                );
                if is_timeout_error_message(&error.to_string()) {
                    MTP_ERR_TIMEOUT
                } else {
                    MTP_ERR_PROVIDER_UNAVAILABLE
                }
            }
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_com_soufianodev_lingallery_native_mtp_NativeMtpBridge_nativeMountDevice(
    mut env: JNIEnv,
    _class: JClass,
    serial_jstr: JString,
    mount_path_jstr: JString,
) -> jint {
    let serial: String = match env.get_string(&serial_jstr) {
        Ok(value) => value.into(),
        Err(_) => return MTP_ERR_GENERIC,
    };
    let mount_path: PathBuf = match env.get_string(&mount_path_jstr) {
        Ok(value) => PathBuf::from(String::from(value)),
        Err(_) => return MTP_ERR_GENERIC,
    };

    let Some(mount_transaction) = begin_mount_transaction(&serial) else {
        lin_log!(
            crate::lin_logger::LEVEL_WARN,
            "mtp_bridge",
            "A mount transaction is already active for {}; refusing an overlapping attempt",
            serial
        );
        return MTP_ERR_GENERIC;
    };
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancellable = gio::Cancellable::new();

    // Register cancellation before discovery and root enumeration. Application
    // shutdown or USB removal can now interrupt the entire mount transaction,
    // not only the later PITS indexing phase.
    let mount_lock = fuse_unmount_lock(&serial);
    {
        let _guard = mount_lock.lock().unwrap_or_else(|error| error.into_inner());
        FUSE_UNMOUNT_RESULTS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&serial);
        CANCEL_FLAGS
            .lock()
            .unwrap()
            .insert(serial.clone(), Arc::clone(&cancelled));
        GIO_CANCELLABLES
            .lock()
            .unwrap()
            .insert(serial.clone(), cancellable.clone());
    }

    let result = mtp_runtime().block_on(async {
        let provider = match GvfsMtpDevice::discover(&serial).await {
            Ok(provider) => provider,
            Err(error) => {
                lin_log!(
                    crate::lin_logger::LEVEL_WARN,
                    "mtp_bridge",
                    "Cannot attach to GVFS session for {}: {}",
                    serial,
                    error
                );
                return if is_timeout_error_message(&error.to_string()) {
                    MTP_ERR_TIMEOUT
                } else {
                    MTP_ERR_PROVIDER_UNAVAILABLE
                };
            }
        };

        if cancelled.load(Ordering::Relaxed) || cancellable.is_cancelled() {
            return MTP_ERR_GENERIC;
        }

        lin_log!(
            crate::lin_logger::LEVEL_DEBUG,
            "mtp_bridge",
            "Enumerating GVFS MTP root for {} at '{}'",
            serial,
            provider.root_uri
        );
        let root_provider = GvfsProvider {
            mount_transaction: Some(Arc::clone(&mount_transaction)),
        };
        let root_entries = match tokio::time::timeout(
            MTP_ROOT_ENUMERATION_TIMEOUT,
            enumerate_directory(
                &root_provider,
                provider.root_uri.clone(),
                cancellable.clone(),
            ),
        )
        .await
        {
            Ok(Ok(entries)) => entries,
            Ok(Err(error)) => {
                lin_log!(
                    crate::lin_logger::LEVEL_ERROR,
                    "mtp_bridge",
                    "GVFS storage enumeration failed for {}: {}",
                    serial,
                    error
                );
                return if error.to_lowercase().contains("permission") {
                    MTP_ERR_PERMISSION
                } else if is_timeout_error_message(&error) {
                    MTP_ERR_TIMEOUT
                } else {
                    MTP_ERR_GENERIC
                };
            }
            Err(_) => {
                if let Err(error) = gvfs_mtp::cancel_on_default_context(&cancellable) {
                    lin_log!(
                        crate::lin_logger::LEVEL_ERROR,
                        "mtp_bridge",
                        "Could not queue GVFS cancellation after storage timeout for {}: {}",
                        serial,
                        error
                    );
                }
                lin_log!(
                    crate::lin_logger::LEVEL_ERROR,
                    "mtp_bridge",
                    "GVFS storage enumeration timed out for {} after {} seconds",
                    serial,
                    MTP_ROOT_ENUMERATION_TIMEOUT.as_secs()
                );
                return MTP_ERR_TIMEOUT;
            }
        };
        if cancelled.load(Ordering::Relaxed) || cancellable.is_cancelled() {
            return MTP_ERR_GENERIC;
        }

        let storages: Vec<StorageRoot> = root_entries
            .iter()
            .filter(|entry| entry.is_dir)
            .map(|entry| StorageRoot {
                name: entry.name.clone(),
                uri: entry.uri.clone(),
            })
            .collect();
        if storages.is_empty() {
            return MTP_ERR_NO_STORAGE;
        }

        let device_name = if provider.display_name.is_empty() {
            serial.clone()
        } else {
            provider.display_name.clone()
        };

        if cancelled.load(Ordering::Relaxed) || cancellable.is_cancelled() {
            return MTP_ERR_GENERIC;
        }

        let fs = LazyGalleryFs::new_empty(mount_path.clone(), &root_entries, cancellable.clone());
        let shared = Arc::clone(&fs.inner.shared);

        let auto_unmount_enabled = auto_unmount_is_supported_for_current_user();
        if !auto_unmount_enabled {
            lin_log!(
                crate::lin_logger::LEVEL_WARN,
                "mtp_bridge",
                "FUSE auto_unmount is disabled because /etc/fuse.conf does not enable user_allow_other"
            );
        }
        let config = gallery_fuse_config(auto_unmount_enabled, &serial);

        let background = match fuser::Session::new(fs, &mount_path, &config)
            .and_then(|session| session.spawn())
        {
            Ok(session) => session,
            Err(error) => {
                lin_log!(
                    crate::lin_logger::LEVEL_ERROR,
                    "mtp_bridge",
                    "FUSE read-through mount failed for {}: {}",
                    serial,
                    error
                );
                return MTP_ERR_MOUNT;
            }
        };

        // Serialize publication of the newly created session with teardown.
        // If disconnect/shutdown won the race while Session::spawn was running,
        // dispose this session here instead of publishing a mount after cleanup.
        let mount_lock = fuse_unmount_lock(&serial);
        let mount_guard = mount_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if cancelled.load(Ordering::Relaxed) || cancellable.is_cancelled() {
            drop(mount_guard);
            let _ = unmount_gallery_session(Some(background), &mount_path, &serial);
            return MTP_ERR_GENERIC;
        }

        FUSE_UNMOUNT_RESULTS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&serial);
        MOUNTS.lock().unwrap().insert(
            serial.clone(),
            MountEntry {
                _session: Some(background),
                mount_path: mount_path.clone(),
                device_name: device_name.clone(),
                image_index_tsv: String::new(),
                image_count: 0,
                index_state: IndexState::Building,
            },
        );
        drop(mount_guard);

        let (fuse_tx, fuse_rx) = mpsc::sync_channel::<Vec<ImageRecord>>(32);
        let fuse_path = mount_path.clone();
        let cancelled_for_fuse = Arc::clone(&cancelled);
        std::thread::spawn(move || {
            for batch in fuse_rx {
                if cancelled_for_fuse.load(Ordering::Relaxed) {
                    break;
                }
                shared.add_records(&batch, &fuse_path);
            }
        });

        let vm = JAVA_VM.lock().unwrap().clone();
        let serial_bg = serial.clone();
        let mount_path_bg = mount_path.clone();
        let device_name_bg = device_name.clone();
        std::thread::spawn(move || {
            indexing_thread(
                storages,
                mount_path_bg,
                serial_bg,
                device_name_bg,
                fuse_tx,
                cancelled,
                cancellable,
                vm,
            );
        });

        lin_log!(
            crate::lin_logger::LEVEL_INFO,
            "mtp_bridge",
            "Mounted {} through the active GVFS MTP session; PITS indexing started",
            serial
        );
        MTP_OK
    });

    if result != MTP_OK {
        cancel_device_io_for_serial(&serial, true);
    }
    result
}

pub(crate) fn with_jni_env<F, R>(vm: &JavaVM, f: F) -> Result<R, jni::errors::Error>
where
    F: FnOnce(&mut JNIEnv) -> Result<R, jni::errors::Error>,
{
    if let Ok(mut env) = vm.get_env() {
        return f(&mut env);
    }
    let mut last_err = None;
    for attempt in 0..3 {
        match vm.attach_current_thread() {
            Ok(mut guard) => return f(&mut guard),
            Err(error) => {
                tracing::warn!(
                    "with_jni_env attach attempt {}/3 failed: {}",
                    attempt + 1,
                    error
                );
                last_err = Some(error);
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    Err(last_err.unwrap_or(jni::errors::Error::JavaException))
}

fn notify_indexing_progress(env: &mut JNIEnv, serial: &str, count: usize) {
    let json = serde_json::json!({ "serial": serial, "count": count });
    call_mtp_callback(env, "onIndexingProgress", serial, &json.to_string());
}

fn notify_indexing_batch(env: &mut JNIEnv, serial: &str, cumulative: usize, batch_tsv: &str) {
    let json = serde_json::json!({
        "serial": serial,
        "cumulative_count": cumulative,
        "batch_tsv": batch_tsv,
    });
    call_mtp_callback(env, "onIndexingBatch", serial, &json.to_string());
}

fn notify_indexing_ready(
    env: &mut JNIEnv,
    serial: &str,
    total: usize,
    elapsed_ms: u64,
    restricted: bool,
) {
    let status = if restricted { "Restricted" } else { "Ready" };
    let json = serde_json::json!({
        "serial": serial,
        "total_count": total,
        "elapsed_ms": elapsed_ms,
        "status": status,
        "restricted_mode": restricted,
    });
    call_mtp_callback(env, "onIndexingReady", serial, &json.to_string());
}

fn notify_indexing_failed(env: &mut JNIEnv, serial: &str, message: &str) {
    let json = serde_json::json!({ "serial": serial, "message": message });
    call_mtp_callback(env, "onIndexingFailed", serial, &json.to_string());
}

fn log_and_clear_jni_exception(env: &mut JNIEnv, context: &str, error: jni::errors::Error) {
    tracing::warn!("{}: {:?}", context, error);
    let _ = env.exception_describe();
    let _ = env.exception_clear();
}

fn call_mtp_callback(env: &mut JNIEnv, method: &str, serial: &str, json: &str) {
    let cls = match env.find_class("com/soufianodev/lingallery/native/mtp/NativeMtpBridge") {
        Ok(class) => class,
        Err(error) => {
            log_and_clear_jni_exception(env, "find NativeMtpBridge", error);
            return;
        }
    };
    let j_serial = match env.new_string(serial) {
        Ok(value) => value,
        Err(error) => {
            log_and_clear_jni_exception(env, "create MTP callback serial", error);
            return;
        }
    };
    let j_json = match env.new_string(json) {
        Ok(value) => value,
        Err(error) => {
            log_and_clear_jni_exception(env, "create MTP callback JSON", error);
            return;
        }
    };
    if let Err(error) = env.call_static_method(
        cls,
        method,
        "(Ljava/lang/String;Ljava/lang/String;)V",
        &[(&j_serial).into(), (&j_json).into()],
    ) {
        log_and_clear_jni_exception(env, &format!("{} {}", method, serial), error);
    }
}

#[no_mangle]
pub extern "system" fn Java_com_soufianodev_lingallery_native_mtp_NativeMtpBridge_nativeCancelDeviceIo(
    mut env: JNIEnv,
    _class: JClass,
    serial_jstr: JString,
) {
    let serial: String = match env.get_string(&serial_jstr) {
        Ok(value) => value.into(),
        Err(_) => return,
    };

    // Cancel on the GLib context that owns the GVFS callbacks. Keep the
    // tracking entries until nativeUnmountDevice performs final teardown.
    cancel_device_io(&serial);
    lin_log!(
        crate::lin_logger::LEVEL_DEBUG,
        "mtp_bridge",
        "Queued cancellation of active GVFS I/O for disconnected device {}",
        serial
    );
}

#[no_mangle]
pub extern "system" fn Java_com_soufianodev_lingallery_native_mtp_NativeMtpBridge_nativeUnmountDevice(
    mut env: JNIEnv,
    _class: JClass,
    serial_jstr: JString,
) -> jboolean {
    let serial: String = match env.get_string(&serial_jstr) {
        Ok(value) => value.into(),
        Err(_) => return JNI_FALSE,
    };

    if unmount_device(&serial) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[no_mangle]
pub extern "system" fn Java_com_soufianodev_lingallery_native_mtp_NativeMtpBridge_nativeCleanupDevice(
    mut env: JNIEnv,
    _class: JClass,
    serial_jstr: JString,
) -> jlong {
    let serial: String = match env.get_string(&serial_jstr) {
        Ok(value) => value.into(),
        Err(_) => return 0,
    };

    let bytes_freed = MOUNTS
        .lock()
        .unwrap()
        .get(&serial)
        .map(|entry| entry.image_index_tsv.len() as jlong)
        .unwrap_or(0);
    if !unmount_device(&serial) {
        lin_log!(
            crate::lin_logger::LEVEL_ERROR,
            "mtp_bridge",
            "Cleanup for {} could not confirm FUSE teardown",
            serial
        );
    }
    tracing::info!("Cleanup for {}: {} bytes freed", serial, bytes_freed);
    let json = serde_json::json!({ "serial": serial, "bytes_freed": bytes_freed });
    call_mtp_callback(
        &mut env,
        "onDeviceCleanupComplete",
        &serial,
        &json.to_string(),
    );
    bytes_freed
}

fn call_void_static(env: &mut JNIEnv, class_name: &str, method: &str, sig: &str, arg: &str) {
    let class = match env.find_class(class_name) {
        Ok(class) => class,
        Err(error) => {
            log_and_clear_jni_exception(env, &format!("find_class {}", class_name), error);
            return;
        }
    };
    let j_arg = match env.new_string(arg) {
        Ok(value) => value,
        Err(error) => {
            log_and_clear_jni_exception(env, &format!("create argument for {}", method), error);
            return;
        }
    };
    if let Err(error) = env.call_static_method(class, method, sig, &[(&j_arg).into()]) {
        log_and_clear_jni_exception(env, &format!("call_static {}", method), error);
    }
}

pub fn notify_device_detected(env: &mut JNIEnv, json: &str) {
    call_void_static(
        env,
        "com/soufianodev/lingallery/native/mtp/NativeMtpBridge",
        "onDeviceConnected",
        "(Ljava/lang/String;)V",
        json,
    );
}

pub fn notify_device_disconnected(env: &mut JNIEnv, serial: &str) {
    call_void_static(
        env,
        "com/soufianodev/lingallery/native/mtp/NativeMtpBridge",
        "onDeviceDisconnected",
        "(Ljava/lang/String;)V",
        serial,
    );
}

pub fn notify_device_error(env: &mut JNIEnv, serial: &str, message: &str) {
    let class = match env.find_class("com/soufianodev/lingallery/native/mtp/NativeMtpBridge") {
        Ok(class) => class,
        Err(error) => {
            log_and_clear_jni_exception(env, "find NativeMtpBridge for onDeviceError", error);
            return;
        }
    };
    let j_serial = match env.new_string(serial) {
        Ok(value) => value,
        Err(error) => {
            log_and_clear_jni_exception(env, "create onDeviceError serial", error);
            return;
        }
    };
    let j_message = match env.new_string(message) {
        Ok(value) => value,
        Err(error) => {
            log_and_clear_jni_exception(env, "create onDeviceError message", error);
            return;
        }
    };
    if let Err(error) = env.call_static_method(
        class,
        "onDeviceError",
        "(Ljava/lang/String;Ljava/lang/String;)V",
        &[(&j_serial).into(), (&j_message).into()],
    ) {
        log_and_clear_jni_exception(env, &format!("onDeviceError {}", serial), error);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn mount_transaction_registry_rejects_overlapping_transactions() {
        let serial = format!("__lingallery_test_{}", std::process::id());
        assert!(!super::has_active_mount_transaction(&serial));

        let transaction = super::begin_mount_transaction(&serial)
            .expect("the first mount transaction should be accepted");
        assert!(super::has_active_mount_transaction(&serial));
        assert!(super::begin_mount_transaction(&serial).is_none());

        drop(transaction);
        assert!(!super::has_active_mount_transaction(&serial));
    }

    #[test]
    fn mount_transaction_remains_active_until_detached_gio_worker_exits() {
        let serial = format!("__lingallery_worker_test_{}", std::process::id());
        let transaction = super::begin_mount_transaction(&serial)
            .expect("the mount transaction should be registered");

        mtp_runtime().block_on(async {
            let semaphore = Arc::new(Semaphore::new(1));
            let permit = Arc::clone(&semaphore).acquire_owned().await.unwrap();
            let worker_transaction = Arc::clone(&transaction);
            let (started_sender, started_receiver) = mpsc::sync_channel(1);
            let (release_sender, release_receiver) = mpsc::sync_channel(1);
            let worker = super::spawn_mtp_blocking(permit, move || {
                let _transaction = worker_transaction;
                started_sender.send(()).unwrap();
                let _ = release_receiver.recv();
            });

            started_receiver
                .recv_timeout(Duration::from_secs(2))
                .expect("the blocking GIO worker should start");
            drop(transaction);
            assert!(super::has_active_mount_transaction(&serial));
            assert!(super::begin_mount_transaction(&serial).is_none());

            release_sender.send(()).unwrap();
            worker.await.unwrap();
        });

        assert!(!super::has_active_mount_transaction(&serial));
    }

    #[test]
    fn blocking_mtp_worker_holds_semaphore_permit_until_operation_finishes() {
        let semaphore = Arc::new(Semaphore::new(1));

        mtp_runtime().block_on(async {
            let permit = Arc::clone(&semaphore).acquire_owned().await.unwrap();
            let (started_sender, started_receiver) = mpsc::sync_channel(1);
            let (release_sender, release_receiver) = mpsc::sync_channel(1);
            let worker = super::spawn_mtp_blocking(permit, move || {
                started_sender.send(()).unwrap();
                let _ = release_receiver.recv();
            });

            started_receiver
                .recv_timeout(Duration::from_secs(2))
                .expect("blocking operation should start");
            assert!(Arc::clone(&semaphore).try_acquire_owned().is_err());

            release_sender.send(()).unwrap();
            worker.await.unwrap();
            assert!(Arc::clone(&semaphore).try_acquire_owned().is_ok());
        });
    }

    #[test]
    fn fuse_waiting_count_parses_kernel_counter_and_rejects_invalid_values() {
        assert_eq!(super::parse_fuse_waiting_count("3\n"), Some(3));
        assert_eq!(super::parse_fuse_waiting_count(" 0 "), Some(0));
        assert_eq!(super::parse_fuse_waiting_count(""), None);
        assert_eq!(super::parse_fuse_waiting_count("busy"), None);
        assert_eq!(super::parse_fuse_waiting_count("-1"), None);
    }

    #[test]
    fn fuse_connection_lookup_requires_the_owned_lingallery_mount() {
        let mount_path = Path::new("/tmp/lingallery-mtp-R58X408CGHD-test");
        let source = super::gallery_fuse_source("R58X408CGHD");
        let matching = format!(
            "42 25 0:51 / {} rw,nosuid,nodev - fuse.lingallery {} rw,user_id=1000,group_id=1000",
            super::escape_mountinfo_path(mount_path),
            source
        );
        assert!(super::is_lingallery_mountinfo(
            &matching,
            mount_path,
            "R58X408CGHD",
            51
        ));

        let other_provider = matching.replace("fuse.lingallery", "fuse.gvfsd-fuse");
        assert!(!super::is_lingallery_mountinfo(
            &other_provider,
            mount_path,
            "R58X408CGHD",
            51
        ));

        let other_device =
            super::is_lingallery_mountinfo(&matching, mount_path, "OTHER_SERIAL", 51);
        assert!(!other_device);

        let other_mount_path = Path::new("/tmp/another-mount");
        assert!(!super::is_lingallery_mountinfo(
            &matching,
            other_mount_path,
            "R58X408CGHD",
            51
        ));

        assert!(!super::is_lingallery_mountinfo(
            &matching,
            mount_path,
            "R58X408CGHD",
            52
        ));
    }

    #[test]
    fn mountinfo_device_numbers_match_linux_stat_encoding() {
        assert_eq!(super::parse_mountinfo_device("0:51"), Some(51));
        assert_eq!(super::parse_mountinfo_device("8:1"), Some(2049));
        assert_eq!(
            super::parse_mountinfo_device("259:65535"),
            Some(267_453_439)
        );
        assert_eq!(super::parse_mountinfo_device("bad"), None);
        assert_eq!(super::parse_mountinfo_device("4096:1"), None);
        assert_eq!(super::parse_mountinfo_device("8:1048576"), None);
    }

    #[test]
    fn mountinfo_path_escapes_kernel_whitespace_and_backslashes() {
        let path = Path::new("/tmp/phone data\\backup\\tname");
        assert_eq!(
            super::escape_mountinfo_path(path),
            "/tmp/phone\\040data\\134backup\\134tname"
        );
    }

    #[test]
    fn fuse_conf_requires_an_uncommented_user_allow_other_directive() {
        assert!(super::fuse_conf_allows_allow_other(
            "# user_allow_other\nuser_allow_other\n"
        ));
        assert!(!super::fuse_conf_allows_allow_other(
            "# user_allow_other\n# mount_max = 1000\n"
        ));
    }

    #[test]
    fn gallery_fuse_config_enables_auto_unmount_only_when_permitted() {
        let enabled = super::gallery_fuse_config(true, "R58X408CGHD");
        assert!(enabled
            .mount_options
            .contains(&MountOption::FSName(super::gallery_fuse_source(
                "R58X408CGHD"
            ))));
        assert!(enabled
            .mount_options
            .contains(&MountOption::Subtype("lingallery".to_string())));
        assert!(enabled.mount_options.contains(&MountOption::RO));
        assert!(enabled.mount_options.contains(&MountOption::NoExec));
        assert!(enabled.mount_options.contains(&MountOption::AutoUnmount));
        assert_eq!(enabled.acl, fuser::SessionACL::RootAndOwner);
        assert_eq!(enabled.n_threads, Some(4));
        assert!(!enabled.clone_fd);

        let fallback = super::gallery_fuse_config(false, "R58X408CGHD");
        assert!(fallback.mount_options.contains(&MountOption::RO));
        assert!(fallback.mount_options.contains(&MountOption::NoExec));
        assert!(!fallback.mount_options.contains(&MountOption::AutoUnmount));
        assert_eq!(fallback.acl, fuser::SessionACL::Owner);
    }

    #[test]
    fn timeout_errors_are_classified_without_misclassifying_other_failures() {
        assert!(super::is_timeout_error_message("Operation timed out"));
        assert!(super::is_timeout_error_message("G_IO_ERROR_TIMED_OUT"));
        assert!(!super::is_timeout_error_message("No active GVFS MTP mount"));
    }
    use super::*;

    #[test]
    fn image_filter_keeps_image_mime_and_supported_extensions() {
        let mime_only = GvfsEntry {
            name: "capture.raw".to_string(),
            uri: "mtp://unit/storage/capture.raw".to_string(),
            is_dir: false,
            size: 12,
            modified_ms: 1,
            content_type: "image/x-raw".to_string(),
        };
        let extension_only = GvfsEntry {
            name: "capture.heic".to_string(),
            uri: "mtp://unit/storage/capture.heic".to_string(),
            is_dir: false,
            size: 12,
            modified_ms: 1,
            content_type: String::new(),
        };
        let document = GvfsEntry {
            name: "notes.txt".to_string(),
            uri: "mtp://unit/storage/notes.txt".to_string(),
            is_dir: false,
            size: 12,
            modified_ms: 1,
            content_type: "text/plain".to_string(),
        };

        assert!(is_supported_image(&mime_only));
        assert!(is_supported_image(&extension_only));
        assert!(!is_supported_image(&document));
    }

    #[test]
    fn android_folder_only_enqueues_media_child() {
        let allowed = GvfsEntry {
            name: "media".to_string(),
            uri: "mtp://unit/storage/Android/media".to_string(),
            is_dir: true,
            size: 0,
            modified_ms: 0,
            content_type: String::new(),
        };
        let denied = GvfsEntry {
            name: "data".to_string(),
            uri: "mtp://unit/storage/Android/data".to_string(),
            ..allowed.clone()
        };
        assert!(should_enqueue_folder(true, &allowed.name));
        assert!(!should_enqueue_folder(true, &denied.name));
        assert!(!should_enqueue_folder(false, "Music"));
        assert!(should_enqueue_folder(false, "Pictures"));
    }

    struct MockProvider {
        directories: HashMap<String, Vec<GvfsEntry>>,
    }

    impl DirectoryProvider for MockProvider {
        fn enumerate(&self, uri: String, cancellable: gio::Cancellable) -> DirectoryFuture<'_> {
            Box::pin(async move {
                if cancellable.is_cancelled() {
                    return Err("cancelled".to_string());
                }
                Ok(self.directories.get(&uri).cloned().unwrap_or_default())
            })
        }
    }

    fn mock_entry(name: &str, uri: &str, is_dir: bool) -> GvfsEntry {
        GvfsEntry {
            name: name.to_string(),
            uri: uri.to_string(),
            is_dir,
            size: if is_dir { 0 } else { 128 },
            modified_ms: 1,
            content_type: if is_dir {
                String::new()
            } else {
                "image/jpeg".to_string()
            },
        }
    }

    fn storage_root() -> StorageRoot {
        StorageRoot {
            name: "Internal storage".to_string(),
            uri: "mtp://unit/storage".to_string(),
        }
    }

    #[test]
    fn pits_mock_preserves_bfs_filters_deduplication_and_incremental_batches() {
        mtp_runtime().block_on(async {
            let root = storage_root();
            let mut directories = HashMap::new();
            directories.insert(
                root.uri.clone(),
                vec![
                    mock_entry("root.jpg", "mtp://unit/storage/root.jpg", false),
                    mock_entry("Album", "mtp://unit/storage/Album", true),
                    mock_entry("Android", "mtp://unit/storage/Android", true),
                    mock_entry("NoMedia", "mtp://unit/storage/NoMedia", true),
                    mock_entry("Music", "mtp://unit/storage/Music", true),
                ],
            );
            directories.insert(
                "mtp://unit/storage/Album".to_string(),
                vec![
                    mock_entry("first.jpg", "mtp://unit/storage/Album/first.jpg", false),
                    mock_entry("first.jpg", "mtp://unit/storage/Album/first.jpg", false),
                    mock_entry("Nested", "mtp://unit/storage/Album/Nested", true),
                ],
            );
            directories.insert(
                "mtp://unit/storage/Album/Nested".to_string(),
                vec![mock_entry(
                    "second.png",
                    "mtp://unit/storage/Album/Nested/second.png",
                    false,
                )],
            );
            directories.insert(
                "mtp://unit/storage/Android".to_string(),
                vec![
                    mock_entry("media", "mtp://unit/storage/Android/media", true),
                    mock_entry("data", "mtp://unit/storage/Android/data", true),
                ],
            );
            directories.insert(
                "mtp://unit/storage/Android/media".to_string(),
                vec![mock_entry(
                    "Pictures",
                    "mtp://unit/storage/Android/media/Pictures",
                    true,
                )],
            );
            directories.insert(
                "mtp://unit/storage/Android/media/Pictures".to_string(),
                vec![mock_entry(
                    "shared.avif",
                    "mtp://unit/storage/Android/media/Pictures/shared.avif",
                    false,
                )],
            );
            directories.insert(
                "mtp://unit/storage/Android/data".to_string(),
                vec![mock_entry(
                    "private.jpg",
                    "mtp://unit/storage/Android/data/private.jpg",
                    false,
                )],
            );
            directories.insert(
                "mtp://unit/storage/NoMedia".to_string(),
                vec![
                    mock_entry(".nomedia", "mtp://unit/storage/NoMedia/.nomedia", false),
                    mock_entry("hidden.jpg", "mtp://unit/storage/NoMedia/hidden.jpg", false),
                    mock_entry("Nested", "mtp://unit/storage/NoMedia/Nested", true),
                ],
            );
            directories.insert(
                "mtp://unit/storage/NoMedia/Nested".to_string(),
                vec![mock_entry(
                    "hidden-deep.jpg",
                    "mtp://unit/storage/NoMedia/Nested/hidden-deep.jpg",
                    false,
                )],
            );
            directories.insert(
                "mtp://unit/storage/Music".to_string(),
                vec![mock_entry(
                    "audio-cover.jpg",
                    "mtp://unit/storage/Music/audio-cover.jpg",
                    false,
                )],
            );

            let provider: Arc<dyn DirectoryProvider> = Arc::new(MockProvider { directories });
            let cancelled = Arc::new(AtomicBool::new(false));
            let batches = Mutex::new(Vec::<usize>::new());
            let progress = Mutex::new(Vec::<usize>::new());
            let on_batch = |batch: &[ImageRecord], _count: usize| {
                batches.lock().unwrap().push(batch.len());
            };
            let on_progress = |count: usize| {
                progress.lock().unwrap().push(count);
            };

            let records = pits_index_storage(
                provider,
                &root,
                Path::new("/tmp/lingallery-pits-test"),
                gio::Cancellable::new(),
                cancelled,
                0,
                &on_progress,
                &on_batch,
            )
            .await
            .unwrap();

            let names: HashSet<String> = records
                .iter()
                .map(|record| record.filename.clone())
                .collect();
            assert_eq!(
                names,
                HashSet::from([
                    "root.jpg".to_string(),
                    "first.jpg".to_string(),
                    "second.png".to_string(),
                    "shared.avif".to_string(),
                ])
            );
            assert_eq!(records.len(), 4);
            assert_eq!(
                records
                    .iter()
                    .filter(|record| record.uri.ends_with("/first.jpg"))
                    .count(),
                1
            );
            assert!(records
                .iter()
                .all(|record| !record.uri.contains("/Android/data/")));
            assert!(records
                .iter()
                .all(|record| !record.uri.contains("/NoMedia/")));
            assert!(records.iter().all(|record| !record.uri.contains("/Music/")));
            assert_eq!(batches.lock().unwrap().iter().sum::<usize>(), 4);
            assert!(batches.lock().unwrap().len() >= 3);
            let progress = progress.lock().unwrap();
            assert_eq!(progress.iter().max(), Some(&4));
            assert!(progress.windows(2).all(|counts| counts[0] <= counts[1]));
        });
    }

    #[test]
    fn pits_mock_enforces_maximum_depth() {
        mtp_runtime().block_on(async {
            let root = storage_root();
            let mut directories = HashMap::new();
            directories.insert(
                root.uri.clone(),
                vec![mock_entry("level-1", "mtp://unit/storage/level-1", true)],
            );
            for level in 1..=10 {
                let uri = format!(
                    "mtp://unit/storage/{}",
                    (1..=level)
                        .map(|n| format!("level-{n}"))
                        .collect::<Vec<_>>()
                        .join("/")
                );
                let mut children = Vec::new();
                if level < 11 {
                    children.push(mock_entry(
                        &format!("level-{}", level + 1),
                        &format!("{uri}/level-{}", level + 1),
                        true,
                    ));
                }
                if level == 10 {
                    children.push(mock_entry(
                        "depth-10.jpg",
                        &format!("{uri}/depth-10.jpg"),
                        false,
                    ));
                }
                directories.insert(uri, children);
            }
            let level_11 = format!(
                "mtp://unit/storage/{}",
                (1..=11)
                    .map(|n| format!("level-{n}"))
                    .collect::<Vec<_>>()
                    .join("/")
            );
            directories.insert(
                level_11.clone(),
                vec![mock_entry(
                    "depth-11.jpg",
                    &format!("{level_11}/depth-11.jpg"),
                    false,
                )],
            );

            let provider: Arc<dyn DirectoryProvider> = Arc::new(MockProvider { directories });
            let records = pits_index_storage(
                provider,
                &root,
                Path::new("/tmp/lingallery-pits-depth"),
                gio::Cancellable::new(),
                Arc::new(AtomicBool::new(false)),
                0,
                &|_| {},
                &|_, _| {},
            )
            .await
            .unwrap();

            assert!(records
                .iter()
                .any(|record| record.filename == "depth-10.jpg"));
            assert!(!records
                .iter()
                .any(|record| record.filename == "depth-11.jpg"));
        });
    }

    #[test]
    fn pits_mock_honors_cancellation() {
        mtp_runtime().block_on(async {
            let root = storage_root();
            let mut directories = HashMap::new();
            directories.insert(
                root.uri.clone(),
                vec![mock_entry(
                    "photo.jpg",
                    "mtp://unit/storage/photo.jpg",
                    false,
                )],
            );
            let provider: Arc<dyn DirectoryProvider> = Arc::new(MockProvider { directories });
            let cancelled = Arc::new(AtomicBool::new(true));
            let records = pits_index_storage(
                provider,
                &root,
                Path::new("/tmp/lingallery-pits-cancel"),
                gio::Cancellable::new(),
                cancelled,
                0,
                &|_| {},
                &|_, _| {},
            )
            .await
            .unwrap();
            assert!(records.is_empty());
        });
    }
}
