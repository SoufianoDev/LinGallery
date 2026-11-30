use anyhow::{anyhow, Context, Result};
use gio::prelude::*;
use std::sync::{mpsc, OnceLock};
use std::thread;

const MOUNT_TRACKER_NAME: &str = "org.gtk.vfs.Daemon";
const MOUNT_TRACKER_PATH: &str = "/org/gtk/vfs/mounttracker";
const MOUNT_TRACKER_INTERFACE: &str = "org.gtk.vfs.MountTracker";
const FILE_ATTRIBUTES: &str = "standard::name,standard::type,standard::size,standard::content-type,time::modified,time::modified-usec";
const FILES_PER_BATCH: i32 = 512;

#[derive(Clone, Debug)]
pub struct GvfsMtpDevice {
    pub host: String,
    pub root_uri: String,
    pub display_name: String,
}

#[derive(Clone, Debug)]
pub struct GvfsEntry {
    pub name: String,
    pub uri: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified_ms: u64,
    pub content_type: String,
}

impl GvfsMtpDevice {
    pub async fn discover(serial: &str) -> Result<Self> {
        let hosts = host_candidates(serial).await?;
        let connection = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>)
            .context("Cannot connect to the session D-Bus")?;

        let reply = connection
            .call_sync(
                Some(MOUNT_TRACKER_NAME),
                MOUNT_TRACKER_PATH,
                MOUNT_TRACKER_INTERFACE,
                "ListMounts",
                None,
                None,
                gio::DBusCallFlags::NONE,
                5_000,
                None::<&gio::Cancellable>,
            )
            .context("Cannot query the GVFS mount registry")?;

        let mounts = reply.child_value(0);
        for index in 0..mounts.n_children() {
            let mount = mounts.child_value(index);
            let Some(mount_spec_index) = mount_spec_index(mount.n_children()) else {
                continue;
            };
            let mount_spec = mount.child_value(mount_spec_index);
            if mount_spec.n_children() != 2 {
                continue;
            }
            let properties = mount_spec.child_value(1);
            let dictionary = glib::VariantDict::new(Some(&properties));
            let Some(mount_type) = dictionary
                .lookup::<Vec<u8>>("type")
                .ok()
                .flatten()
                .and_then(|bytes| string_from_bytes(&bytes))
            else {
                continue;
            };
            if mount_type != "mtp" {
                continue;
            }

            let Some(host) = dictionary
                .lookup::<Vec<u8>>("host")
                .ok()
                .flatten()
                .and_then(|bytes| string_from_bytes(&bytes))
            else {
                continue;
            };
            if !host_matches(&hosts, &host) {
                continue;
            }

            let display_name = mount
                .child_value(2)
                .get::<String>()
                .unwrap_or_else(|| "MTP device".to_string());
            return Ok(Self {
                root_uri: root_uri_for_host(&host),
                host,
                display_name,
            });
        }

        Err(anyhow!(
            "No active GVFS MTP mount matches USB serial {serial}; open the device in a GVFS-based file manager first"
        ))
    }
}

fn modified_time_ms(info: &gio::FileInfo) -> u64 {
    info.attribute_uint64("time::modified") * 1_000
        + u64::from(info.attribute_uint32("time::modified-usec")) / 1_000
}

fn mount_spec_index(field_count: usize) -> Option<usize> {
    (field_count >= 11).then_some(field_count - 2)
}

fn string_from_bytes(bytes: &[u8]) -> Option<String> {
    let value = String::from_utf8_lossy(bytes)
        .trim_end_matches('\0')
        .to_owned();
    (!value.is_empty()).then_some(value)
}

fn host_matches(candidates: &[String], host: &str) -> bool {
    candidates.iter().any(|candidate| candidate == host)
}

fn root_uri_for_host(host: &str) -> String {
    let escaped_host = glib::uri_escape_string(host, Some(""), false);
    // GVFS MTP uses the slash-terminated URI as the device root.
    // Without it, the backend may receive an empty path instead of "/".
    format!("mtp://{escaped_host}/")
}

async fn host_candidates(serial: &str) -> Result<Vec<String>> {
    let devices = nusb::list_devices()
        .await
        .context("Cannot enumerate USB device identities")?;

    let info = devices
        .into_iter()
        .find(|device| device.serial_number() == Some(serial))
        .ok_or_else(|| anyhow!("USB device with serial {serial} is no longer present"))?;

    let mut candidates = Vec::with_capacity(3);
    if let Ok(device) = udev::Device::from_syspath(info.sysfs_path()) {
        if let Some(value) = device.property_value("ID_SERIAL") {
            let value = value.to_string_lossy().into_owned();
            if !value.is_empty() {
                candidates.push(value);
            }
        }
    }

    candidates.push(serial.to_string());
    candidates.push(format!(
        "[usb:{:03},{:03}]",
        info.busnum(),
        info.device_address()
    ));
    candidates.sort();
    candidates.dedup();
    Ok(candidates)
}

// GDaemonFile does not support thread-default main contexts. Keep all async
// GIO operations on the global default context and pump it on one dedicated
// thread. In particular, do not wrap these operations in MainContext::block_on.
fn ensure_gvfs_main_loop() -> Result<()> {
    static GVFS_MAIN_LOOP: OnceLock<std::result::Result<(), String>> = OnceLock::new();

    let result = GVFS_MAIN_LOOP.get_or_init(|| {
        let (ready_sender, ready_receiver) = mpsc::sync_channel(0);

        thread::Builder::new()
            .name("lingallery-gvfs-main".to_string())
            .spawn(move || {
                let main_loop = glib::MainLoop::new(None, false);
                glib::source::idle_add_once(move || {
                    let _ = ready_sender.send(());
                });
                main_loop.run();
            })
            .map_err(|error| format!("Cannot start the GVFS main loop: {error}"))?;

        ready_receiver
            .recv()
            .map_err(|error| format!("GVFS main loop did not start: {error}"))
    });

    result.as_ref().map_err(|error| anyhow!("{error}"))?;
    Ok(())
}

/// Cancel GIO operations on the same global-default-context thread that
/// dispatches their callbacks. GVFS's enumerator has a cross-thread
/// cancellation race when its cancelled signal is emitted concurrently with
/// completion; queueing cancellation here keeps both paths serialized.
pub fn cancel_on_default_context(cancellable: &gio::Cancellable) -> Result<()> {
    ensure_gvfs_main_loop()?;

    let cancellable = cancellable.clone();
    glib::source::idle_add_once(move || cancellable.cancel());
    Ok(())
}

struct PendingDirectoryEnumeration {
    enumerator: gio::FileEnumerator,
    cancellable: gio::Cancellable,
    entries: Vec<GvfsEntry>,
    sender: mpsc::Sender<std::result::Result<Vec<GvfsEntry>, String>>,
}

impl PendingDirectoryEnumeration {
    fn request_next_batch(self) {
        if self.cancellable.is_cancelled() {
            self.finish(Err(
                "GVFS MTP directory enumeration was cancelled".to_string()
            ));
            return;
        }

        let enumerator = self.enumerator.clone();
        let cancellable = self.cancellable.clone();

        enumerator.next_files_async(
            FILES_PER_BATCH,
            glib::Priority::DEFAULT,
            Some(&cancellable),
            move |result| match result {
                Ok(batch) => {
                    let mut state = self;
                    if state.cancellable.is_cancelled() {
                        state.finish(Err(
                            "GVFS MTP directory enumeration was cancelled".to_string()
                        ));
                        return;
                    }

                    if batch.is_empty() {
                        let entries = std::mem::take(&mut state.entries);
                        state.finish(Ok(entries));
                        return;
                    }

                    for info in batch {
                        let name = info.name().to_string_lossy().into_owned();
                        let child = state.enumerator.child(&info);
                        state.entries.push(GvfsEntry {
                            name,
                            uri: child.uri().to_string(),
                            is_dir: info.file_type() == gio::FileType::Directory,
                            size: info.size().max(0) as u64,
                            modified_ms: modified_time_ms(&info),
                            content_type: info
                                .content_type()
                                .map(|value| value.to_string())
                                .unwrap_or_default(),
                        });
                    }
                    state.request_next_batch();
                }
                Err(error) => self.finish(Err(format!(
                    "GVFS failed while reading an MTP directory batch: {error}"
                ))),
            },
        );
    }

    fn finish(self, result: std::result::Result<Vec<GvfsEntry>, String>) {
        let enumerator = self.enumerator.clone();
        let sender = self.sender;

        // Closing is asynchronous and runs on the same default context.
        // Do not pass the cancelled token here: cleanup must still be allowed.
        enumerator.close_async(
            glib::Priority::DEFAULT,
            None::<&gio::Cancellable>,
            move |close_result| {
                let result = match result {
                    Ok(entries) => close_result.map(|()| entries).map_err(|error| {
                        format!("GVFS failed to close the MTP enumerator: {error}")
                    }),
                    Err(error) => Err(error),
                };
                let _ = sender.send(result);
            },
        );
    }
}

pub fn enumerate_children(uri: &str, cancellable: &gio::Cancellable) -> Result<Vec<GvfsEntry>> {
    ensure_gvfs_main_loop()?;

    let (sender, receiver) = mpsc::channel();
    let uri = uri.to_string();
    let cancellable = cancellable.clone();

    // idle_add_once always queues onto the global default context. This keeps
    // GDaemonFile and its enumerator on the one thread that dispatches their
    // callbacks, without assigning a custom thread-default context.
    glib::source::idle_add_once(move || {
        if cancellable.is_cancelled() {
            let _ = sender.send(Err(
                "MTP enumeration cancelled before it started".to_string()
            ));
            return;
        }

        let directory = gio::File::for_uri(&uri);
        let cancellable_for_call = cancellable.clone();
        let cancellable_for_state = cancellable.clone();

        directory.enumerate_children_async(
            FILE_ATTRIBUTES,
            gio::FileQueryInfoFlags::NONE,
            glib::Priority::DEFAULT,
            Some(&cancellable_for_call),
            move |result| match result {
                Ok(enumerator) => {
                    let state = PendingDirectoryEnumeration {
                        enumerator,
                        cancellable: cancellable_for_state,
                        entries: Vec::new(),
                        sender,
                    };
                    if state.cancellable.is_cancelled() {
                        state.finish(Err(
                            "GVFS MTP directory enumeration was cancelled".to_string()
                        ));
                    } else {
                        state.request_next_batch();
                    }
                }
                Err(error) => {
                    let _ = sender.send(Err(format!(
                        "GVFS could not open the MTP directory: {error}"
                    )));
                }
            },
        );
    });

    receiver
        .recv()
        .map_err(|error| anyhow!("GVFS enumeration callback channel closed: {error}"))?
        .map_err(|error| anyhow!(error))
}

pub fn read_range(
    uri: &str,
    offset: u64,
    length: usize,
    cancellable: &gio::Cancellable,
) -> Result<Vec<u8>> {
    let offset = i64::try_from(offset).context("MTP read offset exceeds the GIO range")?;
    let file = gio::File::for_uri(uri);
    let stream = file
        .read(Some(cancellable))
        .context("GVFS could not open the MTP file for reading")?;
    stream
        .seek(offset, glib::SeekType::Set, Some(cancellable))
        .context("GVFS could not seek within the MTP file")?;
    let bytes = stream
        .read_bytes(length, Some(cancellable))
        .context("GVFS failed to read the MTP file range")?;
    Ok(bytes.as_ref().to_vec())
}

#[cfg(test)]
mod tests {
    use gio::prelude::CancellableExt;

    #[test]
    fn cancellation_signal_runs_on_the_gvfs_default_context_thread() {
        use gio::prelude::*;
        use std::sync::mpsc;
        use std::thread;
        use std::time::Duration;

        let caller = thread::current().id();
        let cancellable = gio::Cancellable::new();
        let (sender, receiver) = mpsc::channel();
        let _handler = cancellable
            .connect_cancelled(move |_| {
                let _ = sender.send(thread::current().id());
            })
            .expect("cancellation handler should connect");

        super::cancel_on_default_context(&cancellable)
            .expect("cancellation should be queued on the default context");

        let callback_thread = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("the default context should deliver the cancellation signal");

        assert_ne!(callback_thread, caller);
        assert!(cancellable.is_cancelled());
    }

    #[test]
    fn enumerate_children_returns_immediately_when_already_cancelled() {
        let cancellable = gio::Cancellable::new();
        cancellable.cancel();

        let error = super::enumerate_children("mtp://unused/", &cancellable)
            .expect_err("a pre-cancelled enumeration must not start");

        assert!(error.to_string().contains("cancelled before it started"));
    }

    #[test]
    fn gvfs_callbacks_are_dispatched_on_the_default_context_without_a_thread_default() {
        let caller = std::thread::current().id();
        super::ensure_gvfs_main_loop().expect("GVFS main loop should start");

        let (sender, receiver) = std::sync::mpsc::channel();
        glib::source::idle_add_once(move || {
            let _ = sender.send((
                std::thread::current().id(),
                glib::MainContext::thread_default().is_some(),
            ));
        });

        let (callback_thread, has_thread_default) = receiver
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("the GVFS default context should dispatch idle callbacks");

        assert_ne!(callback_thread, caller);
        assert!(!has_thread_default);
    }

    #[test]
    fn enumerate_children_dispatches_gio_callbacks_on_the_default_context() {
        use gio::prelude::*;
        use std::time::{SystemTime, UNIX_EPOCH};

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after UNIX_EPOCH")
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "lingallery-gio-enumeration-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).expect("temporary directory should be created");
        std::fs::write(directory.join("sample.jpg"), b"fixture")
            .expect("fixture file should be created");

        let uri = gio::File::for_path(&directory).uri().to_string();
        let result = super::enumerate_children(&uri, &gio::Cancellable::new());

        let _ = std::fs::remove_dir_all(&directory);
        let entries = result.expect("GIO should enumerate the temporary directory");

        assert!(entries.iter().any(|entry| entry.name == "sample.jpg"));
    }

    #[test]
    fn gvfs_host_matching_is_exact() {
        let candidates = vec!["usb-device-serial".to_string(), "[usb:001,007]".to_string()];
        assert!(super::host_matches(&candidates, "usb-device-serial"));
        assert!(super::host_matches(&candidates, "[usb:001,007]"));
        assert!(!super::host_matches(&candidates, "usb-device"));
    }

    #[test]
    fn gvfs_storage_uri_escapes_legacy_usb_host_and_targets_root() {
        assert_eq!(
            super::root_uri_for_host("[usb:001,007]"),
            "mtp://%5Busb%3A001%2C007%5D/"
        );
    }

    #[test]
    fn gvfs_storage_uri_targets_root_for_modern_usb_host() {
        assert_eq!(
            super::root_uri_for_host("SAMSUNG_SAMSUNG_Android_R58X408CGHD"),
            "mtp://SAMSUNG_SAMSUNG_Android_R58X408CGHD/"
        );
    }

    #[test]
    fn modification_time_reads_64_bit_seconds_and_microseconds() {
        let info = gio::FileInfo::new();
        info.set_attribute_uint64("time::modified", 1_700_000_000);
        info.set_attribute_uint32("time::modified-usec", 123_456);
        assert_eq!(super::modified_time_ms(&info), 1_700_000_000_123);
    }

    #[test]
    fn mount_spec_index_supports_legacy_and_current_gvfs_signatures() {
        assert_eq!(super::mount_spec_index(11), Some(9));
        assert_eq!(super::mount_spec_index(12), Some(10));
        assert_eq!(super::mount_spec_index(10), None);
    }

    #[test]
    fn gvfs_mount_spec_bytes_decode_as_null_terminated_strings() {
        assert_eq!(super::string_from_bytes(b"mtp\0"), Some("mtp".to_string()));
        assert_eq!(super::string_from_bytes(b""), None);
    }
}
