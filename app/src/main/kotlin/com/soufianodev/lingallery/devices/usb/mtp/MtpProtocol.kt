package com.soufianodev.lingallery.devices.usb.mtp

import com.soufianodev.lingallery.app.AppConst
import com.soufianodev.lingallery.app.Strings
import com.soufianodev.lingallery.devices.core.DeviceActivity
import com.soufianodev.lingallery.devices.core.DeviceActivityMap
import com.soufianodev.lingallery.devices.core.DeviceDisplayNameMetadata
import com.soufianodev.lingallery.devices.core.DeviceDisplayNameResolver
import com.soufianodev.lingallery.devices.core.DeviceIssue
import com.soufianodev.lingallery.devices.core.DeviceManager
import com.soufianodev.lingallery.devices.core.DeviceRepository
import com.soufianodev.lingallery.devices.core.DeviceState
import com.soufianodev.lingallery.devices.core.DeviceUserAction
import com.soufianodev.lingallery.gallery.GalleryStateHolder
import com.soufianodev.lingallery.model.Album
import com.soufianodev.lingallery.native.EventBus
import com.soufianodev.lingallery.native.LinLogger
import com.soufianodev.lingallery.native.MemoryManager
import com.soufianodev.lingallery.native.mtp.NativeMtpBridge
import com.soufianodev.lingallery.native.mtp.MtpEvent
import org.json.JSONObject
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.joinAll
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import java.nio.file.Files
import java.nio.file.Path
import java.util.concurrent.ConcurrentHashMap
import kotlin.io.path.createTempDirectory

class MtpProtocol(
    private val scope: CoroutineScope,
    private val galleryStateHolder: GalleryStateHolder,
    private val displayNameResolver: DeviceDisplayNameResolver,
) : DeviceManager, DeviceRepository {

    companion object {
        private const val BATCH_COALESCE_MS = 150L

        private const val MTP_OK                   = 0
        private const val MTP_ERR_PERMISSION        = 1
        private const val MTP_ERR_NO_STORAGE        = 2
        private const val MTP_ERR_MOUNT             = 3
        private const val MTP_ERR_ANDROID_NO_STORAGE = 4
        private const val MTP_ERR_SAMSUNG_RESTRICTED = 5
        private const val MTP_ERR_PROVIDER_UNAVAILABLE = 6
        private const val MTP_ERR_TIMEOUT = 7
    }

    private val _deviceStates = MutableStateFlow<Map<String, DeviceState>>(emptyMap())
    override val deviceStates: StateFlow<Map<String, DeviceState>> = _deviceStates.asStateFlow()

    private val _pendingUserActions = MutableStateFlow<Map<String, DeviceUserAction>>(emptyMap())
    override val pendingUserActions: StateFlow<Map<String, DeviceUserAction>> = _pendingUserActions.asStateFlow()

    private val _deviceDisconnected = MutableSharedFlow<String>(extraBufferCapacity = 4)
    override val deviceDisconnected: SharedFlow<String> = _deviceDisconnected.asSharedFlow()

    private val _deviceActivities = MutableStateFlow(DeviceActivityMap())
    override val deviceActivities: StateFlow<DeviceActivityMap> = _deviceActivities.asStateFlow()

    private val mountPaths = ConcurrentHashMap<String, Path>()
    private val lastBatchUpdates = ConcurrentHashMap<String, Long>()
    private var mountJob: Job? = null
    private var initialized = false
    @Volatile private var stopping = false

    private val serialJobs = ConcurrentHashMap<String, Job>()
    private val mountingSerials = ConcurrentHashMap.newKeySet<String>()
    private val suppressedSerials = ConcurrentHashMap.newKeySet<String>()

    override fun init(scope: CoroutineScope) {}

    override fun start() {
        if (initialized) return
        stopping = false
        cleanupStaleMounts()
        mountJob = scope.launch {
            EventBus.mtpEvents.collect { event ->
                handleEvent(event)
            }
        }
        initialized = true
        LinLogger.i("MtpProtocol", "Started")
    }

    override fun stop() {
        stopping = true

        // Stop the event collector first so it cannot add new per-device
        // jobs after the shutdown snapshot has been taken.
        val eventJob = mountJob
        eventJob?.cancel()
        mountJob = null
        runBlocking(Dispatchers.IO) {
            eventJob?.join()
        }

        // Cancel every known serial, including mount attempts that have not
        // yet published a FUSE mount path.
        val jobsToJoin = serialJobs.values.toList()
        val serialsToCancel = HashSet<String>().apply {
            addAll(serialJobs.keys)
            addAll(mountPaths.keys)
            addAll(_deviceStates.value.keys)
        }
        serialsToCancel.forEach { serial ->
            runCatching { NativeMtpBridge.cancelDeviceIo(serial) }
                .onFailure { LinLogger.e("MtpProtocol", "Failed to cancel native I/O for $serial", it) }
        }

        jobsToJoin.forEach { it.cancel() }

        // JNI mount/probe calls are synchronous inside their coroutines. Wait
        // for those transactions to observe native cancellation before taking
        // the final mount snapshot and exiting the JVM.
        runBlocking(Dispatchers.IO) {
            jobsToJoin.joinAll()
        }
        serialJobs.clear()
        mountingSerials.clear()
        suppressedSerials.forEach { NativeMtpBridge.allowAutomaticDetection(it) }
        suppressedSerials.clear()

        // A disconnect may already have removed its path from mountPaths while
        // native teardown is still running, so include paths retained in the
        // Disconnecting state as well.
        val mountsToClose = HashMap(mountPaths)
        _deviceStates.value.forEach { (serial, state) ->
            val path = when (state) {
                is MtpDeviceState.Connected -> state.mountPath
                is MtpDeviceState.Ready -> state.mountPath
                is MtpDeviceState.IndexFailed -> state.mountPath
                is MtpDeviceState.Disconnecting -> state.mountPath
                else -> null
            }
            if (path != null) mountsToClose.putIfAbsent(serial, path)
        }

        // stop() runs on the shutdown worker, not the Compose event thread.
        // Complete native FUSE teardown before allowing the JVM to exit.
        mountsToClose.forEach { (serial, mountDir) ->
            val unmounted = runCatching { NativeMtpBridge.unmountDevice(serial) }
                .getOrElse {
                    LinLogger.e("MtpProtocol", "Native FUSE unmount failed for $serial", it)
                    false
                }
            runCatching { NativeMtpBridge.cleanupDevice(serial) }
                .onFailure { LinLogger.e("MtpProtocol", "Native cleanup failed for $serial", it) }

            if (unmounted) {
                mountPaths.remove(serial, mountDir)
                NativeMtpBridge.clearMountPath(serial)
                runCatching { Files.deleteIfExists(mountDir) }
                    .onFailure { LinLogger.w("MtpProtocol", "Could not remove mount directory $mountDir: ${it.message}") }
            } else {
                LinLogger.e(
                    "MtpProtocol",
                    "FUSE unmount was not confirmed for $serial; preserving mount directory $mountDir"
                )
            }
        }

        NativeMtpBridge.setBufferedMode(false)
        LinLogger.endBufferedMode()
        _deviceStates.value = emptyMap()
        _deviceActivities.value = DeviceActivityMap()
        _pendingUserActions.value = emptyMap()
        initialized = false
        LinLogger.i("MtpProtocol", "Stopped")
    }

    private suspend fun handleEvent(event: MtpEvent) {
        when (event) {
            is MtpEvent.DeviceDetected -> {
                if (stopping) return
                if (event.serial in suppressedSerials) {
                    LinLogger.d("MtpProtocol", "DeviceDetected suppressed for ${event.serial} (waiting for user action)")
                    return
                }
                serialJobs.remove(event.serial)?.cancel()
                serialJobs[event.serial] = scope.launch {
                    _deviceStates.value = _deviceStates.value + (event.serial to MtpDeviceState.Detected(
                        serial = event.serial,
                        manufacturer = event.manufacturer,
                        model = event.model,
                    ))
                    updateActivity(event.serial, DeviceActivity.Connecting(
                        deviceId = event.serial,
                        deviceName = getDeviceDisplayName(event.serial),
                    ))
                    mountDevice(event.serial, event.manufacturer, event.model)
                }
            }

            is MtpEvent.DeviceAlbumCreated -> {
                val placeholder = Album(
                    path = event.mountPath,
                    name = event.friendlyName,
                    images = emptyList(),
                    previewPath = null,
                    isDeviceAlbum = true,
                    statusText = "0",
                    statusIsTransition = true,
                )
                galleryStateHolder.updateState { state ->
                    state.copy(
                        albums = listOf(placeholder) + state.albums,
                    )
                }
                updateActivity(event.serial, DeviceActivity.Scanning(
                    deviceId = event.serial,
                    deviceName = getDeviceDisplayName(event.serial),
                    itemsFound = 0,
                ))
                _deviceStates.value = _deviceStates.value + (event.serial to MtpDeviceState.Connected(
                    serial = event.serial,
                    manufacturer = event.manufacturer,
                    model = event.model,
                    friendlyName = event.friendlyName,
                    mountPath = event.mountPath,
                ))
            }

            is MtpEvent.DeviceAlbumProgress -> {
                var deviceName = ""
                galleryStateHolder.updateState { state ->
                    val idx = state.albums.indexOfFirst { it.path == event.mountPath }
                    if (idx < 0) return@updateState state
                    deviceName = state.albums[idx].name
                    val newText = "${event.count}"
                    if (state.albums[idx].statusText == newText) return@updateState state
                    val albums = state.albums.toMutableList()
                    albums[idx] = albums[idx].copy(statusText = newText)
                    state.copy(albums = albums)
                }
                if (deviceName.isNotEmpty()) {
                    updateActivity(event.serial, DeviceActivity.Indexing(
                        deviceId = event.serial,
                        deviceName = deviceName,
                        itemsFound = event.count,
                    ))
                }
            }

            is MtpEvent.DeviceAlbumBatch -> {
                NativeMtpBridge.appendBatch(event.serial, event.batchTsv)
                val now = System.currentTimeMillis()
                val lastUpdate = lastBatchUpdates[event.serial] ?: 0L
                if (now - lastUpdate >= BATCH_COALESCE_MS) {
                    lastBatchUpdates[event.serial] = now
                    val images = NativeMtpBridge.getAccumulatedImages(event.serial)
                    var deviceName = ""
                    galleryStateHolder.updateState { state ->
                        val idx = state.albums.indexOfFirst { it.path == event.mountPath }
                        if (idx < 0) return@updateState state
                        val album = state.albums[idx]
                        deviceName = album.name
                        val statusText = if (images.isNotEmpty()) "${images.size} images" else "Discovering images..."
                        val updated = album.copy(
                            images = images,
                            statusText = statusText,
                            previewPath = album.previewPath ?: images.firstOrNull()?.path,
                        )
                        val albums = state.albums.toMutableList()
                        albums[idx] = updated
                        state.copy(albums = albums)
                    }
                    if (deviceName.isNotEmpty()) {
                        updateActivity(event.serial, DeviceActivity.Indexing(
                            deviceId = event.serial,
                            deviceName = deviceName,
                            itemsFound = images.size,
                        ))
                    }
                }
            }

            is MtpEvent.DeviceAlbumReady -> {
                val batchImages = NativeMtpBridge.getAccumulatedImages(event.serial)
                val finalImages = withContext(Dispatchers.IO) {
                    NativeMtpBridge.getNativeIndexedImages(event.serial)
                }
                val images = finalImages ?: batchImages
                galleryStateHolder.updateState { state ->
                    val idx = state.albums.indexOfFirst { it.path == event.mountPath }
                    if (idx < 0) return@updateState state
                    val updated = state.albums[idx].copy(
                        images = images,
                        statusText = null,
                        statusIsTransition = false,
                        isDeviceAlbum = true,
                    )
                    val albums = state.albums.toMutableList()
                    albums[idx] = updated
                    state.copy(albums = albums)
                }
                removeActivity(event.serial)
                val albumName = galleryStateHolder.uiState.value.albums
                    .firstOrNull { it.path == event.mountPath }?.name
                    ?: getDeviceDisplayName(event.serial)
                galleryStateHolder.setStatus("$albumName: ${images.size} images")
                galleryStateHolder.requestScrollToTop()
                _deviceStates.value = _deviceStates.value + (event.serial to MtpDeviceState.Ready(
                    serial = event.serial,
                    manufacturer = event.manufacturer,
                    model = event.model,
                    friendlyName = albumName,
                    mountPath = event.mountPath,
                    albumCount = images.size,
                ))
                NativeMtpBridge.setBufferedMode(false)
                LinLogger.endBufferedMode()
            }

            is MtpEvent.DeviceAlbumFailed -> {
                removeActivity(event.serial)
                galleryStateHolder.updateState { state ->
                    val idx = state.albums.indexOfFirst { it.path == event.mountPath }
                    if (idx < 0) return@updateState state
                    val updated = state.albums[idx].copy(
                        statusText = "Indexing failed",
                        statusIsTransition = false,
                    )
                    val albums = state.albums.toMutableList()
                    albums[idx] = updated
                    state.copy(albums = albums)
                }
                _deviceStates.value = _deviceStates.value + (event.serial to MtpDeviceState.IndexFailed(
                    serial = event.serial,
                    manufacturer = event.manufacturer,
                    model = event.model,
                    mountPath = event.mountPath,
                    message = event.message,
                ))
                galleryStateHolder.setStatus(event.message)
            }

            is MtpEvent.DeviceDisconnected -> {
                // Stop native GIO requests immediately. The UI disconnect grace
                // period must not leave GVFS operations running against an
                // MTP mount that the desktop may already be tearing down.
                NativeMtpBridge.cancelDeviceIo(event.serial)
                serialJobs.remove(event.serial)?.cancel()
                val mountPath = event.mountPath ?: mountPaths[event.serial]
                if (mountPath != null) {
                    val devName = getDeviceDisplayName(event.serial)
                    galleryStateHolder.setStatus("$devName disconnected")
                    _deviceStates.value = _deviceStates.value + (event.serial to MtpDeviceState.Disconnecting(
                        serial = event.serial,
                        manufacturer = event.manufacturer,
                        model = event.model,
                        friendlyName = devName,
                        mountPath = mountPath,
                    ))
                    scope.launch {
                        delay(AppConst.DISCONNECT_TIMEOUT_MS)
                        val currentState = _deviceStates.value[event.serial]
                        if (currentState is MtpDeviceState.Disconnecting) {
                            handleDisconnect(event.serial)
                        }
                    }
                } else {
                    handleDisconnect(event.serial)
                }
            }

            is MtpEvent.DeviceError -> {
                removeActivity(event.serial)
                val name = getDeviceDisplayName(event.serial)
                galleryStateHolder.setStatus("$name error: ${event.message}")
                _deviceStates.value = _deviceStates.value + (event.serial to MtpDeviceState.Error(
                    serial = event.serial,
                    manufacturer = event.manufacturer,
                    model = event.model,
                    message = event.message,
                ))
            }

            is MtpEvent.DevicePermissionDenied -> {
                recordIssue(event.serial, DeviceIssue.PermissionRequired)
                _deviceStates.value = _deviceStates.value + (event.serial to MtpDeviceState.PermissionDenied(
                    serial = event.serial,
                    manufacturer = event.manufacturer,
                    model = event.model,
                    friendlyName = "",
                    reason = event.reason,
                ))
                removeActivity(event.serial)
            }

            is MtpEvent.DeviceQueued -> {
                val name = event.friendlyName
                _deviceStates.value = _deviceStates.value + (event.serial to MtpDeviceState.Queued(
                    serial = event.serial,
                    manufacturer = event.manufacturer,
                    model = event.model,
                    friendlyName = name,
                    detectedAtNanos = event.detectedAtNanos,
                ))
                val queuedPath = Path.of("/__queued__/${event.serial}")
                galleryStateHolder.updateState { state ->
                    state.copy(albums = listOf(
                        Album(
                            path = queuedPath,
                            name = name,
                            images = emptyList(),
                            previewPath = null,
                            isDeviceAlbum = true,
                            statusText = "Queued",
                            statusIsTransition = true,
                        )
                    ) + state.albums)
                }
            }

            is MtpEvent.DeviceCleanupComplete -> {
                NativeMtpBridge.cleanupStaleMounts()
            }
        }
    }

    private fun mountDevice(serial: String, manufacturer: String, model: String): Path? {
        if (stopping) return null
        val name = getDeviceDisplayName(serial)

        if (!mountingSerials.add(serial)) {
            LinLogger.w("MtpProtocol", "$name: already mounting, skipping")
            return null
        }
        LinLogger.d("MtpProtocol", "$name: mounting serial=$serial")

        try {
            if (stopping) return null
            val probeResult = NativeMtpBridge.probeDevice(serial)
            when (probeResult) {
                MTP_OK -> Unit
                MTP_ERR_PROVIDER_UNAVAILABLE -> {
                    val reason = "No active GVFS MTP session — open this device in your file manager first. LinGallery will not take ownership of the USB device."
                    LinLogger.w("MtpProtocol", "$name: $reason")
                    suppressAutomaticDetection(serial)
                    recordIssue(serial, DeviceIssue.ProviderUnavailable)
                    _deviceStates.value = _deviceStates.value + (serial to MtpDeviceState.Error(
                        serial = serial, manufacturer = manufacturer, model = model, message = reason,
                    ))
                    removeActivity(serial)
                    return null
                }
                MTP_ERR_PERMISSION -> {
                    val reason = "Permission denied — unlock your phone and accept the file access prompt"
                    LinLogger.w("MtpProtocol", "$name: probe → $reason")
                    suppressAutomaticDetection(serial)
                    recordIssue(serial, DeviceIssue.PermissionRequired)
                    _deviceStates.value = _deviceStates.value + (serial to MtpDeviceState.PermissionDenied(
                        serial = serial, manufacturer = manufacturer, model = model, friendlyName = "", reason = reason,
                    ))
                    removeActivity(serial)
                    return null
                }
                MTP_ERR_ANDROID_NO_STORAGE -> {
                    val reason = "Unlock your phone and accept the \"Allow access to device data?\" prompt"
                    LinLogger.w("MtpProtocol", "$name: probe → $reason")
                    suppressAutomaticDetection(serial)
                    recordIssue(serial, DeviceIssue.DeviceLocked)
                    _deviceStates.value = _deviceStates.value + (serial to MtpDeviceState.PermissionDenied(
                        serial = serial, manufacturer = manufacturer, model = model, friendlyName = "", reason = reason,
                    ))
                    removeActivity(serial)
                    return null
                }
                MTP_ERR_NO_STORAGE -> {
                    val reason = "No accessible storage — unlock your phone and accept the file access prompt"
                    LinLogger.w("MtpProtocol", "$name: probe → $reason")
                    suppressAutomaticDetection(serial)
                    recordIssue(serial, DeviceIssue.StorageUnavailable)
                    _deviceStates.value = _deviceStates.value + (serial to MtpDeviceState.Error(
                        serial = serial, manufacturer = manufacturer, model = model, message = reason,
                    ))
                    removeActivity(serial)
                    return null
                }
                MTP_ERR_TIMEOUT -> {
                    val reason = "The GVFS MTP provider did not respond within 5 seconds"
                    LinLogger.w("MtpProtocol", "$name: $reason")
                    suppressAutomaticDetection(serial)
                    recordIssue(serial, DeviceIssue.Timeout)
                    _deviceStates.value = _deviceStates.value + (serial to MtpDeviceState.Error(
                        serial = serial, manufacturer = manufacturer, model = model, message = reason,
                    ))
                    removeActivity(serial)
                    return null
                }
                else -> {
                    val reason = "The shared GVFS MTP provider could not be queried"
                    LinLogger.e("MtpProtocol", "$name: $reason")
                    suppressAutomaticDetection(serial)
                    recordIssue(serial, DeviceIssue.Unknown(code = probeResult))
                    _deviceStates.value = _deviceStates.value + (serial to MtpDeviceState.Error(
                        serial = serial, manufacturer = manufacturer, model = model, message = reason,
                    ))
                    removeActivity(serial)
                    return null
                }
            }

            if (stopping) return null
            val mountDir = try {
                createTempDirectory("lingallery-mtp-$serial")
            } catch (e: Exception) {
                LinLogger.e("MtpProtocol", "Failed to create mount dir: ${e.message}")
                return null
            }

            NativeMtpBridge.setBufferedMode(true)
            LinLogger.startBufferedMode()

            NativeMtpBridge.registerMountPath(serial, mountDir)

            if (stopping) {
                NativeMtpBridge.clearMountPath(serial)
                runCatching { Files.deleteIfExists(mountDir) }
                NativeMtpBridge.setBufferedMode(false)
                LinLogger.endBufferedMode()
                return null
            }

            val result = NativeMtpBridge.mountDevice(serial, mountDir)

            if (stopping) {
                NativeMtpBridge.cancelDeviceIo(serial)
                val unmounted = runCatching { NativeMtpBridge.unmountDevice(serial) }.getOrDefault(false)
                runCatching { NativeMtpBridge.cleanupDevice(serial) }
                NativeMtpBridge.clearMountPath(serial)
                if (unmounted) runCatching { Files.deleteIfExists(mountDir) }
                else LinLogger.e("MtpProtocol", "Shutdown could not confirm cleanup for in-flight mount $serial")
                NativeMtpBridge.setBufferedMode(false)
                LinLogger.endBufferedMode()
                return null
            }

            if (result != MTP_OK) {
                NativeMtpBridge.clearMountPath(serial)
                try { Files.deleteIfExists(mountDir) } catch (_: Exception) {}
                NativeMtpBridge.setBufferedMode(false)
                LinLogger.endBufferedMode()
                val reason = when (result) {
                    MTP_ERR_PERMISSION         -> "Permission denied — unlock your phone and accept the file access prompt"
                    MTP_ERR_PROVIDER_UNAVAILABLE -> "No active GVFS MTP session — open this device in your file manager first. LinGallery will not take ownership of the USB device."
                    MTP_ERR_ANDROID_NO_STORAGE -> "Unlock your phone and accept the \"Allow access to device data?\" prompt"
                    MTP_ERR_NO_STORAGE         -> "No accessible storage — unlock your phone and accept the file access prompt"
                    MTP_ERR_TIMEOUT            -> "The GVFS MTP storage enumeration timed out after 15 seconds"
                    MTP_ERR_MOUNT              -> "FUSE mount failed"
                    MTP_ERR_SAMSUNG_RESTRICTED -> "Samsung restricted MTP mode"
                    else                       -> "Mount failed (code $result)"
                }
                LinLogger.e("MtpProtocol", "$name: $reason")
                when (result) {
                    MTP_ERR_PERMISSION -> {
                        suppressAutomaticDetection(serial)
                        recordIssue(serial, DeviceIssue.PermissionRequired)
                        _deviceStates.value = _deviceStates.value + (serial to MtpDeviceState.PermissionDenied(
                            serial = serial, manufacturer = manufacturer, model = model, friendlyName = "", reason = reason,
                        ))
                    }
                    MTP_ERR_ANDROID_NO_STORAGE -> {
                        suppressAutomaticDetection(serial)
                        recordIssue(serial, DeviceIssue.DeviceLocked)
                        _deviceStates.value = _deviceStates.value + (serial to MtpDeviceState.PermissionDenied(
                            serial = serial, manufacturer = manufacturer, model = model, friendlyName = "", reason = reason,
                        ))
                    }
                    MTP_ERR_NO_STORAGE -> {
                        suppressAutomaticDetection(serial)
                        recordIssue(serial, DeviceIssue.StorageUnavailable)
                        galleryStateHolder.setStatus("$name: $reason")
                        _deviceStates.value = _deviceStates.value + (serial to MtpDeviceState.Error(
                            serial = serial, manufacturer = manufacturer, model = model, message = reason,
                        ))
                    }
                    MTP_ERR_PROVIDER_UNAVAILABLE -> {
                        suppressAutomaticDetection(serial)
                        recordIssue(serial, DeviceIssue.ProviderUnavailable)
                        galleryStateHolder.setStatus("$name: $reason")
                        _deviceStates.value = _deviceStates.value + (serial to MtpDeviceState.Error(
                            serial = serial, manufacturer = manufacturer, model = model, message = reason,
                        ))
                    }
                    MTP_ERR_TIMEOUT -> {
                        suppressAutomaticDetection(serial)
                        recordIssue(serial, DeviceIssue.Timeout)
                        galleryStateHolder.setStatus("$name: $reason")
                        _deviceStates.value = _deviceStates.value + (serial to MtpDeviceState.Error(
                            serial = serial, manufacturer = manufacturer, model = model, message = reason,
                        ))
                    }
                    else -> {
                        suppressAutomaticDetection(serial)
                        recordIssue(serial, DeviceIssue.Unknown(code = result))
                        galleryStateHolder.setStatus("$name: $reason")
                        _deviceStates.value = _deviceStates.value + (serial to MtpDeviceState.Error(
                            serial = serial, manufacturer = manufacturer, model = model, message = reason,
                        ))
                    }
                }
                removeActivity(serial)
                return null
            }

            mountPaths[serial] = mountDir
            suppressedSerials.remove(serial)
            NativeMtpBridge.allowAutomaticDetection(serial)
            updateActivity(serial, DeviceActivity.Mounting(
                deviceId = serial,
                deviceName = name,
            ))
            _deviceStates.value = _deviceStates.value + (serial to MtpDeviceState.Mounting(
                serial = serial,
                manufacturer = manufacturer,
                model = model,
            ))

            val mountInfo = try {
                JSONObject(NativeMtpBridge.getMountInfo(serial))
            } catch (_: Exception) { null }
            val deviceName = mountInfo?.optString("device_name", "")?.ifBlank {
                getDeviceDisplayName(serial)
            } ?: getDeviceDisplayName(serial)

            EventBus.emit(MtpEvent.DeviceAlbumCreated(
                serial = serial,
                manufacturer = manufacturer,
                model = model,
                mountPath = mountDir,
                friendlyName = deviceName,
            ))

            return mountDir
        } finally {
            mountingSerials.remove(serial)
        }
    }

    override fun cancelConnection(deviceId: String) {
        LinLogger.i("MtpProtocol", "cancelConnection: $deviceId")
        suppressAutomaticDetection(deviceId)
        runCatching { NativeMtpBridge.cancelDeviceIo(deviceId) }
            .onFailure { LinLogger.e("MtpProtocol", "Failed to cancel native I/O for $deviceId", it) }
        serialJobs[deviceId]?.cancel()
    }

    override fun establishConnection(deviceId: String) {
        if (stopping) return
        val state = _deviceStates.value[deviceId] as? MtpDeviceState
        val manufacturer = state?.manufacturer ?: ""
        val model = state?.model ?: ""

        // Clear the previous issue before retrying so the same failure can be emitted again.
        _pendingUserActions.update { it - deviceId }
        suppressedSerials.remove(deviceId)
        serialJobs[deviceId]?.cancel()
        serialJobs[deviceId] = scope.launch {
            withContext(Dispatchers.IO) {
                LinLogger.i("MtpProtocol", "establishConnection: $deviceId (manufacturer=$manufacturer, model=$model)")
                _deviceStates.value = _deviceStates.value + (deviceId to MtpDeviceState.Detected(
                    serial = deviceId,
                    manufacturer = manufacturer,
                    model = model,
                ))
                updateActivity(deviceId, DeviceActivity.Connecting(
                    deviceId = deviceId,
                    deviceName = getDeviceDisplayName(deviceId),
                ))
                mountDevice(deviceId, manufacturer, model)
            }
        }
    }

    override fun getDeviceDisplayName(deviceId: String): String {
        val state = _deviceStates.value[deviceId] as? MtpDeviceState
        return displayNameResolver.resolve(
            metadata = DeviceDisplayNameMetadata(
                friendlyName = state?.friendlyName?.takeIf { it.isNotBlank() },
                model = state?.model?.takeIf { it.isNotBlank() },
            ),
            deviceId = deviceId,
            fallbackLabel = Strings.Device.androidPhone,
        )
    }

    private suspend fun handleDisconnect(serial: String) {
        suppressedSerials.remove(serial)
        NativeMtpBridge.allowAutomaticDetection(serial)
        removeActivity(serial)
        _pendingUserActions.update { it - serial }
        _deviceDisconnected.tryEmit(serial)
        scope.launch {
            val mountDir = mountPaths.remove(serial)

            val unmounted = withContext(Dispatchers.IO) {
                val result = NativeMtpBridge.unmountDevice(serial)
                NativeMtpBridge.cleanupDevice(serial)
                result
            }

            if (unmounted && mountDir != null) {
                NativeMtpBridge.clearMountPath(serial)
                runCatching { Files.deleteIfExists(mountDir) }
                    .onFailure { LinLogger.w("MtpProtocol", "Could not remove mount directory $mountDir: ${it.message}") }
            } else if (!unmounted) {
                LinLogger.e(
                    "MtpProtocol",
                    "FUSE unmount was not confirmed after disconnect for $serial; preserving mount directory $mountDir"
                )
            }

            _deviceStates.value = _deviceStates.value.toMutableMap().also { it.remove(serial) }

            if (mountDir != null) {
                galleryStateHolder.updateState { it.removeAlbumsByPrefix(mountDir) }
            }

            val s = galleryStateHolder.uiState.value
            val sel = s.currentAlbum
            val isDeviceAlbum = sel != null && mountedRoots.any { sel.path.startsWith(it) }
            if (isDeviceAlbum) {
                galleryStateHolder.setStatus("${sel.name}: ${sel.images.size} images")
            } else {
                galleryStateHolder.setStatus(Strings.Status.summary(s.albums.size, s.albums.sumOf { it.images.size }))
            }

            MemoryManager.trimAfterDisconnect()
        }
    }

    val mountedRoots: List<Path>
        get() = mountPaths.values.toList()

    val mountedSerials: Set<String>
        get() = mountPaths.keys.toSet()

    fun getMountPath(serial: String): Path? = mountPaths[serial]

    private fun suppressAutomaticDetection(serial: String) {
        suppressedSerials.add(serial)
        NativeMtpBridge.suppressAutomaticDetection(serial)
    }

    private fun recordIssue(deviceId: String, issue: DeviceIssue) {
        _pendingUserActions.value = _pendingUserActions.value + (deviceId to DeviceUserAction(
            deviceId = deviceId,
            issue = issue,
        ))
    }

    private fun updateActivity(deviceId: String, activity: DeviceActivity) {
        val current = _deviceActivities.value.activities.toMutableMap()
        current[deviceId] = activity
        _deviceActivities.value = DeviceActivityMap(activities = current)
    }

    private fun removeActivity(deviceId: String) {
        val current = _deviceActivities.value.activities.toMutableMap()
        current.remove(deviceId)
        _deviceActivities.value = DeviceActivityMap(activities = current)
    }

    private fun cleanupStaleMounts() {
        try {
            val pb = ProcessBuilder("mount", "-t", "fuse")
            pb.redirectErrorStream(true)
            val process = pb.start()
            val output = process.inputStream.bufferedReader().readText()
            for (line in output.lines()) {
                if (line.contains("lingallery-mtp")) {
                    val parts = line.split(" ")
                    if (parts.size >= 3) {
                        try {
                            val umount = ProcessBuilder("fusermount", "-uz", parts[2])
                                .redirectErrorStream(true)
                                .start()
                            umount.waitFor()
                        } catch (_: Exception) {}
                        try {
                            Files.deleteIfExists(java.nio.file.Paths.get(parts[2]))
                        } catch (_: Exception) {}
                    }
                }
            }
        } catch (_: Exception) {}
    }
}
