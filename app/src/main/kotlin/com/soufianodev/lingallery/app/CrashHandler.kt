package com.soufianodev.lingallery.app

import java.awt.EventQueue
import java.io.PrintWriter
import java.io.StringWriter
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference

data class CrashInfo(
    val throwable: Throwable,
    val thread: Thread,
    val timestamp: Long,
    val appVersion: String
) {
    fun toIssueBody(): String {
        val sw = StringWriter()
        val pw = PrintWriter(sw)
        throwable.printStackTrace(pw)
        val trace = sw.toString().lines().take(50).joinToString("\n")
        return buildString {
            appendLine("## Steps to reproduce")
            appendLine("(Describe what you were doing when the crash occurred)")
            appendLine()
            appendLine("## Crash details")
            appendLine("- **App version**: $appVersion")
            appendLine("- **OS**: ${System.getProperty("os.name")} ${System.getProperty("os.version")}")
            appendLine("- **Java**: ${System.getProperty("java.version")}")
            appendLine("- **Thread**: ${thread.name}")
            appendLine()
            appendLine("### Stack trace")
            appendLine("```")
            append(trace)
            appendLine()
            appendLine("```")
        }
    }
}

/** Compose is primary. If its event loop cannot present/respond to the dialog,
 * SIGABRT hands the failure to whatever Linux crash reporter is installed.
 * Linux has no portable API to force GNOME/KDE/Apport/ABRT to show a dialog.
 */
object CrashHandler : Thread.UncaughtExceptionHandler {
    private val installed = AtomicBoolean(false)
    private val activeCrash = AtomicReference<CrashInfo?>(null)
    private val lastCrash = AtomicReference<CrashInfo?>(null)
    private val onCrash = AtomicReference<((CrashInfo) -> Unit)?>(null)
    private val deliveredCrash = AtomicReference<CrashInfo?>(null)
    private val dialogPresented = AtomicBoolean(false)
    private val crashHandled = AtomicBoolean(false)
    private val lastUiHeartbeatNanos = AtomicLong(0L)
    @Volatile private var previousHandler: Thread.UncaughtExceptionHandler? = null

    fun setOnCrashListener(listener: (CrashInfo) -> Unit) {
        onCrash.set(listener)
        activeCrash.get()?.let(::dispatchCrash)
    }

    fun consume(): CrashInfo? = lastCrash.getAndSet(null)

    fun markDialogPresented() {
        if (activeCrash.get() == null) return
        dialogPresented.set(true)
        reportUiHeartbeat()
    }

    fun reportUiHeartbeat() {
        if (dialogPresented.get() && !crashHandled.get()) lastUiHeartbeatNanos.set(System.nanoTime())
    }

    fun markCrashHandled() {
        crashHandled.set(true)
        activeCrash.set(null)
        lastCrash.set(null)
        deliveredCrash.set(null)
        dialogPresented.set(false)
        lastUiHeartbeatNanos.set(0L)
    }

    fun install() {
        if (!installed.compareAndSet(false, true)) return
        previousHandler = Thread.getDefaultUncaughtExceptionHandler()
        Thread.setDefaultUncaughtExceptionHandler(this)
    }

    override fun uncaughtException(thread: Thread, throwable: Throwable) {
        val info = CrashInfo(throwable, thread, System.currentTimeMillis(), AppConst.APP_VERSION)
        lastCrash.set(info)
        if (throwable is VirtualMachineError) {
            // A fatal VM condition (most notably OutOfMemoryError) means GUI recovery
            // cannot be trusted. Hand it to Linux's configured crash handling directly.
            triggerSystemCrashReporter()
            delegateToPreviousHandler(thread, throwable)
            return
        }
        if (throwable is ThreadDeath) {
            delegateToPreviousHandler(thread, throwable)
            return
        }
        crashHandled.set(false)
        dialogPresented.set(false)
        lastUiHeartbeatNanos.set(0L)
        activeCrash.set(info)
        deliveredCrash.set(null)
        dispatchCrash(info)
        startUiWatchdog(info)
        delegateToPreviousHandler(thread, throwable)
    }

    private fun dispatchCrash(info: CrashInfo) {
        val listener = onCrash.get() ?: return
        if (!deliveredCrash.compareAndSet(null, info)) return
        try {
            EventQueue.invokeLater {
                try { listener(info) }
                catch (uiError: Throwable) { uiError.printStackTrace(System.err) }
            }
        } catch (dispatchError: Exception) {
            deliveredCrash.compareAndSet(info, null)
            dispatchError.printStackTrace(System.err)
        }
    }
    private fun delegateToPreviousHandler(thread: Thread, throwable: Throwable) {
        val delegate = previousHandler
        if (delegate != null && delegate !== this) {
            try { delegate.uncaughtException(thread, throwable) }
            catch (handlerError: Throwable) { handlerError.printStackTrace(System.err) }
        } else {
            throwable.printStackTrace(System.err)
        }
    }

    private fun startUiWatchdog(crash: CrashInfo) {
        Thread({
            val startedAt = System.nanoTime()
            val firstDialogTimeout = TimeUnit.SECONDS.toNanos(10)
            val heartbeatTimeout = TimeUnit.SECONDS.toNanos(10)
            while (!crashHandled.get() && activeCrash.get() === crash) {
                val now = System.nanoTime()
                val presented = dialogPresented.get()
                if (!presented && now - startedAt >= firstDialogTimeout) {
                    triggerSystemCrashReporter()
                    return@Thread
                }
                if (presented) {
                    if (now - lastUiHeartbeatNanos.get() > heartbeatTimeout) {
                        triggerSystemCrashReporter()
                        return@Thread
                    }
                    // A real AWT event-queue round trip proves the UI event thread
                    // can still process work; a coroutine heartbeat alone cannot.
                    EventQueue.invokeLater {
                        if (!crashHandled.get() && activeCrash.get() === crash) {
                            reportUiHeartbeat()
                        }
                    }
                }
                try { Thread.sleep(500) } catch (_: InterruptedException) { return@Thread }
            }
        }, "LinGallery-Crash-UI-Watchdog").apply { isDaemon = true; start() }
    }

    private fun triggerSystemCrashReporter() {
        if (!System.getProperty("os.name", "").lowercase().contains("linux")) {
            Runtime.getRuntime().halt(1)
            return
        }
        val pid = ProcessHandle.current().pid()
        try {
            // Real SIGABRT: installed Apport/ABRT/systemd-coredump handlers may capture it.
            ProcessBuilder("/bin/sh", "-c", "kill -ABRT $pid").redirectErrorStream(true).start()
        } catch (_: Exception) {
            Runtime.getRuntime().halt(134)
        }
    }
}