package com.soufianodev.lingallery.app

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Surface
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.Window
import androidx.compose.ui.window.application
import androidx.compose.ui.window.rememberWindowState
import java.awt.Dimension
import com.github.panpf.sketch.PlatformContext
import com.github.panpf.sketch.SingletonSketch
import com.github.panpf.sketch.Sketch
import com.soufianodev.lingallery.ui.theme.DarkPalette
import com.soufianodev.lingallery.ui.theme.LinGalleryTheme
import io.github.vinceglb.filekit.FileKit
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.cancel
import kotlin.system.exitProcess

fun main() = application {
    // Install before library and UI initialization so early startup errors are covered.
    CrashHandler.install()
    FileKit.init(appId = "com.soufianodev.lingallery")
    System.setProperty("jdk.nio.file.WatchService.maxEventsPerPoll", "16384")

    SingletonSketch.setSafe {
        Sketch.Builder(PlatformContext.INSTANCE).apply {
            logger(level = com.github.panpf.sketch.util.Logger.Level.Warn)
        }.build()
    }

    val appScope = remember { CoroutineScope(SupervisorJob() + Dispatchers.Default) }
    val windowState = rememberWindowState(width = 1400.dp, height = 900.dp)
    var crashInfo by remember { mutableStateOf<CrashInfo?>(null) }

    SideEffect {
        CrashHandler.setOnCrashListener { info -> crashInfo = info }
    }

    Window(
        onCloseRequest = {
            appScope.cancel()
            exitApplication()
            exitProcess(0)
        },
        title = Strings.App.name,
        state = windowState
    ) {
        val density = LocalDensity.current
        val minWindowWidth = with(density) { 360.dp.roundToPx() }
        val minWindowHeight = with(density) { 340.dp.roundToPx() }
        SideEffect {
            window.minimumSize = Dimension(minWindowWidth, minWindowHeight)
        }

        val module = remember {
            AppModule(appScope, window).also { it.init() }
        }
        LaunchedEffect(crashInfo) {
            if (crashInfo != null) {
                CrashHandler.markDialogPresented()
                while (true) {
                    CrashHandler.reportUiHeartbeat()
                    delay(750L)
                }
            } else {
                CrashHandler.markCrashHandled()
            }
        }
        LinGalleryTheme(darkTheme = true) {
            when {
                crashInfo != null -> CrashErrorDialog(
                    crash = crashInfo!!,
                    onReportIssue = {
                        val info = crashInfo
                        CrashHandler.markCrashHandled()
                        if (info != null) runCatching { IssueReporter.open("App Crash", info.toIssueBody()) }
                        crashInfo = null
                    },
                    onExit = {
                        CrashHandler.markCrashHandled()
                        exitApplication()
                        exitProcess(1)
                    }
                )
                else -> App(module)
            }
        }
        DisposableEffect(module) {
            onDispose { module.cleanup() }
        }
    }
}

@Composable
internal fun CrashErrorDialog(
    crash: CrashInfo,
    onReportIssue: () -> Unit,
    onExit: () -> Unit
) {
    Dialog(onDismissRequest = {}, properties = DialogProperties(usePlatformDefaultWidth = false)) {
        Surface(modifier = Modifier.size(width = 420.dp, height = 340.dp), shape = RoundedCornerShape(20.dp)) {
            Column(modifier = Modifier.fillMaxSize().padding(24.dp)) {
                Text("Application Error", fontWeight = FontWeight.ExtraBold, fontSize = 20.sp)
                Spacer(modifier = Modifier.height(14.dp))
                Text("An unexpected error occurred. LinGallery could not continue this operation.", fontSize = 13.sp)
                Spacer(modifier = Modifier.height(12.dp))
                Text(
                    text = "${crash.throwable::class.simpleName}: ${crash.throwable.message ?: "No additional details"}",
                    fontSize = 12.sp,
                    color = DarkPalette.ERROR,
                    maxLines = 4
                )
                Spacer(modifier = Modifier.height(8.dp))
                Text(
                    text = "App version: ${crash.appVersion}",
                    fontSize = 11.sp,
                    color = androidx.compose.material3.MaterialTheme.colorScheme.onSurfaceVariant
                )
                Spacer(modifier = Modifier.weight(1f))
                Row(modifier = Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                    Button(onClick = onReportIssue, modifier = Modifier.weight(1f),
                        colors = ButtonDefaults.buttonColors(containerColor = DarkPalette.PRIMARY),
                        shape = RoundedCornerShape(12.dp)) { Text("Report Issue") }
                    Button(onClick = onExit, modifier = Modifier.weight(1f),
                        colors = ButtonDefaults.buttonColors(containerColor = DarkPalette.ERROR),
                        shape = RoundedCornerShape(12.dp)) { Text("Exit App") }
                }
            }
        }
    }
}
@Composable
internal fun NativeLibErrorDialog(
    onReportIssue: () -> Unit,
    onExit: () -> Unit
) {
    AlertDialog(
        onDismissRequest = {},
        title = {
            Text(
                text = "Native Library Not Found",
                fontWeight = FontWeight.ExtraBold
            )
        },
        text = {
            Column(modifier = Modifier.fillMaxWidth()) {
                Text(
                    text = "The Rust native library (lingallery_native) could not be loaded. This library is required for image processing and MTP device support.",
                    fontSize = 13.sp
                )
                Text(
                    text = "Please ensure the application is built correctly with the native module.",
                    fontSize = 13.sp,
                    modifier = Modifier.padding(top = 8.dp)
                )
            }
        },
        confirmButton = {
            Button(
                onClick = onReportIssue,
                colors = ButtonDefaults.buttonColors(containerColor = DarkPalette.PRIMARY),
                shape = RoundedCornerShape(20.dp)
            ) { Text("Report Issue") }
        },
        dismissButton = {
            Button(
                onClick = onExit,
                colors = ButtonDefaults.buttonColors(containerColor = DarkPalette.ERROR),
                shape = RoundedCornerShape(20.dp)
            ) { Text("Exit") }
        }
    )
}
