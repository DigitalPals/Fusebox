package com.digitalpals.fusebox

import android.app.Application
import androidx.test.core.app.ApplicationProvider
import com.digitalpals.fusebox.data.AppUpdater
import com.digitalpals.fusebox.data.AppVersion
import com.digitalpals.fusebox.data.AutoUpdateOutcome
import com.digitalpals.fusebox.data.ReleasePicker
import com.digitalpals.fusebox.data.SecureStorage
import kotlinx.coroutines.test.runTest
import mockwebserver3.MockResponse
import mockwebserver3.MockWebServer
import okhttp3.Headers
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import java.security.KeyPair
import java.security.KeyPairGenerator
import java.security.MessageDigest
import java.security.Signature
import java.security.spec.ECGenParameterSpec
import java.util.Base64

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class AppUpdaterTest {

    private fun generateTestKeyPair(): KeyPair =
        KeyPairGenerator.getInstance("EC").apply {
            initialize(ECGenParameterSpec("secp256r1"))
        }.generateKeyPair()

    private fun publicKeyBase64(kp: KeyPair): String =
        Base64.getEncoder().encodeToString(kp.public.encoded)

    private fun signPayload(payload: String, kp: KeyPair): String {
        val sig = Signature.getInstance("SHA256withECDSA")
        sig.initSign(kp.private)
        sig.update(payload.toByteArray(Charsets.UTF_8))
        return Base64.getEncoder().encodeToString(sig.sign())
    }

    private fun escapeJson(s: String): String =
        s.replace("\\", "\\\\").replace("\"", "\\\"").replace("\n", "\\n")

    private fun signedManifest(
        kp: KeyPair,
        version: String,
        downloadUrl: String,
        sizeBytes: Long,
        sha256: String?,
        keyId: String = "test-key-1",
        notes: String = "New update",
        schema: Int = 1,
        overrideSignature: String? = null,
    ): String {
        val shaField = if (sha256 != null) """"sha256":"$sha256",""" else ""
        val payload = """{"downloadUrl":"$downloadUrl","publishedAt":"2026-12-09T12:00:00Z","releaseNotes":"${escapeJson(notes)}",${shaField}"sizeBytes":$sizeBytes,"tagName":"android-v$version","version":"$version","versionCode":10}"""
        val sig = overrideSignature ?: signPayload(payload, kp)
        return """{"schema":$schema,"keyId":"$keyId","signature":"$sig","payload":"${escapeJson(payload)}"}"""
    }

    private fun sha256(bytes: ByteArray) =
        MessageDigest.getInstance("SHA-256").digest(bytes).joinToString("") { "%02x".format(it) }

    @Test
    fun versionParsingAndOrdering() {
        val v100 = AppVersion.parse("1.0.0")!!
        val v101 = AppVersion.parse("android-v1.0.1")!!
        val v102 = AppVersion.parse("v1.0.2")!!
        val v1010 = AppVersion.parse("1.0.10")!!
        val v110 = AppVersion.parse("1.1.0")!!
        val v110rc = AppVersion.parse("android-v1.1.0-rc.1")!!

        assertTrue(v100 < v101)
        assertTrue(v101 < v102)
        assertTrue(v102 < v1010)
        assertTrue(v1010 < v110rc)
        assertTrue(v110rc < v110)
        assertNull(AppVersion.parse("not-a-version"))
    }

    @Test
    fun releasePickerVerifiesSignatureAndRejectsTamperingAndUntrustedUrls() {
        val kp = generateTestKeyPair()
        val otherKp = generateTestKeyPair()
        val keys = mapOf("test-key-1" to publicKeyBase64(kp))
        val sha = "aa525cd941b8d6c7ca39a6f24ea02e5f883dcfe74b7b0741e79cf6cae97a407f"
        val url = "https://download.cybex.net/fusebox/android/fusebox-1.0.9-sideload.apk"
        val valid = signedManifest(kp, "1.0.9", url, 5_100_000L, sha)

        val found = ReleasePicker.pickUpdate(valid, "1.0.8", trustedKeys = keys)
        assertNotNull(found)
        assertEquals("1.0.9", found!!.version)
        assertEquals("android-v1.0.9", found.tagName)
        assertEquals(url, found.downloadUrl)
        assertEquals(5_100_000L, found.sizeBytes)
        assertEquals(sha, found.expectedSha256)

        // Already on 1.0.9 -> no update
        assertNull(ReleasePicker.pickUpdate(valid, "1.0.9", trustedKeys = keys))

        // Tampered payload must fail signature verification
        val tampered = valid.replace("5100000", "5100001")
        try {
            ReleasePicker.pickUpdate(tampered, "1.0.8", trustedKeys = keys)
            fail("Expected signature check failure")
        } catch (e: IllegalStateException) {
            assertTrue(e.message.orEmpty().contains("signature", ignoreCase = true))
        }

        // Wrong signing key must fail
        val wrongKey = signedManifest(otherKp, "1.0.9", url, 5_100_000L, sha)
        try {
            ReleasePicker.pickUpdate(wrongKey, "1.0.8", trustedKeys = keys)
            fail("Expected wrong key failure")
        } catch (e: IllegalStateException) {
            assertTrue(e.message.orEmpty().contains("signature", ignoreCase = true))
        }

        // Unknown keyId must fail
        val unknownKey = signedManifest(kp, "1.0.9", url, 5_100_000L, sha, keyId = "unknown-key")
        try {
            ReleasePicker.pickUpdate(unknownKey, "1.0.8", trustedKeys = keys)
            fail("Expected unknown key failure")
        } catch (e: IllegalStateException) {
            assertTrue(e.message.orEmpty().contains("signing key", ignoreCase = true))
        }

        // Untrusted download host must fail even with valid signature
        val evilUrl = signedManifest(kp, "1.0.9", "https://evil.example/fusebox.apk", 5_100_000L, sha)
        try {
            ReleasePicker.pickUpdate(evilUrl, "1.0.8", trustedKeys = keys)
            fail("Expected untrusted host failure")
        } catch (e: IllegalStateException) {
            assertTrue(e.message.orEmpty().contains("trusted hosts", ignoreCase = true))
        }
    }

    @Test
    fun updaterChecksDownloadsVerifiesSha256AndReusesEtag304() = runTest {
        val kp = generateTestKeyPair()
        val keys = mapOf("test-key-1" to publicKeyBase64(kp))
        val apkBytes = "fake-apk-payload-for-checksum-verification".toByteArray()
        val goodSha = sha256(apkBytes)
        val badSha = "0".repeat(64)

        val server = MockWebServer()
        server.start()
        try {
            val apkUrl = server.url("/fusebox/android/fusebox-1.0.9-sideload.apk").toString()
            val manifest = signedManifest(kp, "1.0.9", apkUrl, apkBytes.size.toLong(), goodSha)

            server.enqueue(
                MockResponse(
                    code = 200,
                    headers = Headers.headersOf("ETag", "\"v109-etag\""),
                    body = manifest,
                ),
            )
            server.enqueue(MockResponse(code = 304))
            server.enqueue(MockResponse(code = 200, body = String(apkBytes)))

            val context = ApplicationProvider.getApplicationContext<Application>()
            val storage = SecureStorage(context)
            val updater = AppUpdater(
                context = context,
                storage = storage,
                releasesUrl = server.url("/fusebox/android/latest.json").toString(),
                currentVersion = "1.0.8",
                selfUpdateEnabled = true,
                trustedKeys = keys,
                allowInsecureLoopback = true,
            )

            val info = updater.checkForUpdates(manual = true)
            assertNotNull(info)
            assertEquals("1.0.9", info!!.version)
            assertEquals(goodSha, info.expectedSha256)
            assertEquals("\"v109-etag\"", storage.updateManifestEtag)

            // Second check sends If-None-Match and reuses cached manifest on 304
            val info304 = updater.checkForUpdates(manual = true)
            assertNotNull(info304)
            assertEquals("1.0.9", info304!!.version)
            val req1 = server.takeRequest()
            val req2 = server.takeRequest()
            assertNull(req1.headers["If-None-Match"])
            assertEquals("\"v109-etag\"", req2.headers["If-None-Match"])

            val downloaded = updater.downloadApkForTest(info)
            assertTrue(downloaded.isFile)
            assertEquals(apkBytes.size.toLong(), downloaded.length())

            // Corrupt checksum must be rejected and file deleted
            server.enqueue(MockResponse(code = 200, body = String(apkBytes)))
            try {
                updater.downloadApkForTest(info.copy(version = "1.0.10", expectedSha256 = badSha))
                fail("Expected checksum mismatch failure")
            } catch (e: IllegalStateException) {
                assertTrue(e.message.orEmpty().contains("checksum mismatch", ignoreCase = true))
            }
        } finally {
            server.close()
        }
    }

    private fun updaterFor(server: MockWebServer, storage: SecureStorage, kp: KeyPair) = AppUpdater(
        context = ApplicationProvider.getApplicationContext<Application>(),
        storage = storage,
        releasesUrl = server.url("/fusebox/android/latest.json").toString(),
        currentVersion = "1.0.3",
        selfUpdateEnabled = true,
        trustedKeys = mapOf("test-key-1" to publicKeyBase64(kp)),
        allowInsecureLoopback = true,
    )

    @Test
    fun automaticUpdatesNeverInstallWhatTheyCannotCheck() = runTest {
        val kp = generateTestKeyPair()
        val context = ApplicationProvider.getApplicationContext<Application>()
        shadowOf(context.packageManager).setCanRequestPackageInstalls(true)
        val apk = "not-really-an-apk".toByteArray()
        val server = MockWebServer()
        server.start()
        try {
            val apkUrl = server.url("/fusebox/android/fusebox-1.0.4-sideload.apk").toString()
            val storage = SecureStorage(context).apply { autoUpdate = true; autoUpdateFailedVersion = null }
            val updater = updaterFor(server, storage, kp)

            // A manifest without a SHA-256 is only offered, never installed by itself.
            server.enqueue(MockResponse(code = 200, body = signedManifest(kp, "1.0.4", apkUrl, apk.size.toLong(), sha256 = null)))
            assertEquals(AutoUpdateOutcome.NO_CHECKSUM, updater.autoUpdate())
            assertEquals("1.0.4", updater.state.value.available?.version)
            assertEquals(1, server.requestCount)

            // Automatic updates off: the banner still offers it, nothing is downloaded.
            storage.autoUpdate = false
            server.enqueue(MockResponse(code = 200, body = signedManifest(kp, "1.0.4", apkUrl, apk.size.toLong(), sha256(apk))))
            assertEquals(AutoUpdateOutcome.OFF, updater.autoUpdate())
            assertEquals(2, server.requestCount)

            // A download that isn't a Fusebox APK signed like this one is refused and kept off
            // for a day, so a bad release isn't fetched every 6 hours.
            storage.autoUpdate = true
            server.enqueue(MockResponse(code = 200, body = signedManifest(kp, "1.0.4", apkUrl, apk.size.toLong(), sha256(apk))))
            server.enqueue(MockResponse(code = 200, body = String(apk)))
            assertEquals(AutoUpdateOutcome.FAILED, updater.autoUpdate())
            assertEquals("The download is not an Android app", updater.state.value.error)
            assertEquals("1.0.4", storage.autoUpdateFailedVersion)
            assertTrue(!updater.state.value.installing && !updater.state.value.downloading)
            server.enqueue(MockResponse(code = 200, body = signedManifest(kp, "1.0.4", apkUrl, apk.size.toLong(), sha256(apk))))
            assertEquals(AutoUpdateOutcome.FAILED_RECENTLY, updater.autoUpdate())
            assertEquals("no second download", 5, server.requestCount)
        } finally {
            server.close()
        }
    }

    @Test
    fun withoutInstallPermissionItAsksOncePerVersion() = runTest {
        val kp = generateTestKeyPair()
        val context = ApplicationProvider.getApplicationContext<Application>()
        shadowOf(context.packageManager).setCanRequestPackageInstalls(false)
        val apk = "payload".toByteArray()
        val server = MockWebServer()
        server.start()
        try {
            val apkUrl = server.url("/fusebox/android/fusebox-1.0.4-sideload.apk").toString()
            val storage = SecureStorage(context).apply { autoUpdate = true; permissionPromptedVersion = null }
            val updater = updaterFor(server, storage, kp)
            server.enqueue(MockResponse(code = 200, body = signedManifest(kp, "1.0.4", apkUrl, apk.size.toLong(), sha256(apk))))
            assertEquals(AutoUpdateOutcome.NEEDS_PERMISSION, updater.autoUpdate())
            assertEquals("1.0.4", storage.permissionPromptedVersion)
            assertEquals("nothing downloaded", 1, server.requestCount)
        } finally {
            server.close()
        }
    }
}
