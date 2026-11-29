package com.soufianodev.lingallery.devices.ui

import com.soufianodev.lingallery.app.Strings
import com.soufianodev.lingallery.devices.core.DeviceActivityMap
import com.soufianodev.lingallery.devices.core.DeviceIssue
import com.soufianodev.lingallery.devices.core.DeviceRepository
import com.soufianodev.lingallery.devices.core.DeviceState
import com.soufianodev.lingallery.devices.core.DeviceUiEffect
import com.soufianodev.lingallery.devices.core.DeviceUserAction
import com.soufianodev.lingallery.ui.icons.MobileBlock
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class DeviceIssuePresenterTest {
    private class TestDeviceRepository : DeviceRepository {
        override val deviceStates: StateFlow<Map<String, DeviceState>> =
            MutableStateFlow(emptyMap())
        override val deviceActivities: StateFlow<DeviceActivityMap> =
            MutableStateFlow(DeviceActivityMap())
        override val pendingUserActions =
            MutableStateFlow<Map<String, DeviceUserAction>>(emptyMap())
        override val deviceDisconnected: SharedFlow<String> = MutableSharedFlow()

        override fun establishConnection(deviceId: String) = Unit
        override fun cancelConnection(deviceId: String) = Unit
        override fun getDeviceDisplayName(deviceId: String) = "Test Phone"
    }

    private val presenter = DeviceIssuePresenter(Strings.DeviceIssue, TestDeviceRepository())

    private fun dialog(issue: DeviceIssue): DeviceIssueDisplayData {
        val effect = presenter.present(DeviceUserAction("test-device", issue))
        assertTrue("Expected a dialog for $issue", effect is DeviceUiEffect.Dialog)
        return (effect as DeviceUiEffect.Dialog).displayData
    }

    @Test
    fun storageUnavailableShowsActionableStepsAndRetryActions() {
        val display = dialog(DeviceIssue.StorageUnavailable)

        assertEquals("No Storage Available on Test Phone", display.title)
        assertTrue(display.message.contains("GVFS"))
        assertTrue(display.steps.size >= 4)
        assertTrue(display.steps.any { it.contains("File Transfer (MTP)") })
        assertEquals(MobileBlock, display.icon)
        assertEquals("Retry", display.primaryAction.label)
        assertEquals(DialogActionKind.RETRY, display.primaryAction.kind)
        assertEquals("Cancel", display.secondaryAction?.label)
        assertEquals(DialogActionKind.CANCEL, display.secondaryAction?.kind)
    }

    @Test
    fun providerUnavailableShowsPhoneIconAndFileManagerGuidance() {
        val display = dialog(DeviceIssue.ProviderUnavailable)

        assertEquals("Cannot Reach Test Phone", display.title)
        assertTrue(display.message.contains("active GVFS MTP session"))
        assertTrue(display.steps.any { it.contains("file manager") })
        assertEquals(MobileBlock, display.icon)
        assertEquals(DialogActionKind.RETRY, display.primaryAction.kind)
        assertEquals(DialogActionKind.CANCEL, display.secondaryAction?.kind)
    }

    @Test
    fun timeoutShowsActionableStepsAndRetryActions() {
        val display = dialog(DeviceIssue.Timeout)

        assertEquals("Connection Timed Out: Test Phone", display.title)
        assertTrue(display.message.contains("connection deadline"))
        assertTrue(display.steps.size >= 4)
        assertEquals(MobileBlock, display.icon)
        assertEquals(DialogActionKind.RETRY, display.primaryAction.kind)
        assertEquals(DialogActionKind.CANCEL, display.secondaryAction?.kind)
    }

    @Test
    fun unknownIssuePreservesNativeErrorCode() {
        val display = dialog(DeviceIssue.Unknown(code = 42))

        assertTrue(display.message.contains("code 42"))
    }
}
