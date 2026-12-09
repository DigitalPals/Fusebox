package com.digitalpals.fusebox.data

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.Settings
import androidx.core.content.FileProvider
import com.digitalpals.fusebox.BuildConfig
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.withContext
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import okhttp3.HttpUrl.Companion.toHttpUrlOrNull
import okhttp3.OkHttpClient
import okhttp3.Request
import java.io.File
import java.io.FileOutputStream
import java.security.KeyFactory
import java.security.MessageDigest
import java.security.Signature
import java.security.spec.X509EncodedKeySpec
import java.util.Base64
import java.util.concurrent.TimeUnit

/** Semantic version parser for `1.0.2`, `v1.0.2`, or `android-v1.0.2`. */
data class AppVersion(
    val major: Int,
    val minor: Int,
    val patch: Int,
    val preRelease: String? = null,
) : Comparable<AppVersion> {
    override fun compareTo(other: AppVersion): Int {
        if (major != other.major) return major.compareTo(other.major)
        if (minor != other.minor) return minor.compareTo(other.minor)
        if (patch != other.patch) return patch.compareTo(other.patch)
        return when {
            preRelease == null && other.preRelease == null -> 0
            preRelease == null -> 1
            other.preRelease == null -> -1
            else -> preRelease.compareTo(other.preRelease)
        }
    }

    override fun toString(): String =
        if (preRelease == null) "$major.$minor.$patch" else "$major.$minor.$patch-$preRelease"

    companion object {
        private val REGEX = Regex("""^(?:android-)?v?(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?$""")

        fun parse(raw: String): AppVersion? {
            val m = REGEX.matchEntire(raw.trim()) ?: return null
            val maj = m.groupValues[1].toIntOrNull() ?: return null
            val min = m.groupValues[2].toIntOrNull() ?: return null
            val pat = m.groupValues[3].toIntOrNull() ?: return null
            val pre = m.groupValues[4].takeIf { it.isNotEmpty() }
            return AppVersion(maj, min, pat, pre)
        }
    }
}

data class AppUpdateInfo(
    val version: String,
    val tagName: String,
    val downloadUrl: String,
    val sizeBytes: Long,
    val expectedSha256: String? = null,
    val releaseNotes: String? = null,
    val htmlUrl: String? = null,
)

data class UpdateUiState(
    val supported: Boolean = true,
    val autoUpdate: Boolean = true,
    val checking: Boolean = false,
    val available: AppUpdateInfo? = null,
    val dismissedVersion: String? = null,
    val downloading: Boolean = false,
    val downloadProgress: Float = 0f,
    val downloadedVersion: String? = null,
    val installing: Boolean = false,
    val needsInstallPermission: Boolean = false,
    val statusMessage: String? = null,
    val error: String? = null,
) {
    /** Banner appears above screens whenever an undismissed update (or active download) exists. */
    val showBanner: Boolean
        get() = supported && available != null &&
            (downloading || installing || needsInstallPermission || available.version != dismissedVersion)
}

@Serializable
internal data class SignedUpdateManifestDto(
    val schema: Int = 0,
    val keyId: String = "",
    val signature: String = "",
    val payload: String = "",
)

@Serializable
internal data class AndroidManifestPayloadDto(
    val version: String = "",
    val versionCode: Int = 0,
    val tagName: String = "",
    val downloadUrl: String = "",
    val sizeBytes: Long = 0L,
    val sha256: String? = null,
    val releaseNotes: String? = null,
    val htmlUrl: String? = null,
    val publishedAt: String? = null,
)

object ReleasePicker {
    private val HEX64 = Regex("""^[0-9a-fA-F]{64}$""")

    /** Pinned ECDSA P-256 SPKI public keys (base64 DER) for Fusebox Android update manifests. */
    val DEFAULT_TRUSTED_KEYS: Map<String, String> = mapOf(
        "fusebox-android-1" to
            "MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEuN860Tlk0eJu52/8x72ENwjHtZIp" +
            "75iX8AEbiX3NMyXzFUzcS1mlt1J3J3o9uTwu7D2cPe/HQJITyH2H9xbyTA==",
    )

    val DEFAULT_ALLOWED_DOWNLOAD_HOSTS: Set<String> = setOf(
        "download.cybex.net",
        "github.com",
        "objects.githubusercontent.com",
        "release-assets.githubusercontent.com",
    )

    fun normalizeSha256(raw: String?): String? =
        raw?.trim()?.takeIf { HEX64.matches(it) }?.lowercase()

    fun verifySignature(
        payload: String,
        signatureBase64: String,
        publicKeyBase64: String,
    ): Boolean = runCatching {
        val spki = Base64.getDecoder().decode(publicKeyBase64.replace(Regex("""\s+"""), ""))
        val pubKey = KeyFactory.getInstance("EC").generatePublic(X509EncodedKeySpec(spki))
        val sigBytes = Base64.getDecoder().decode(signatureBase64.trim())
        val verifier = Signature.getInstance("SHA256withECDSA")
        verifier.initVerify(pubKey)
        verifier.update(payload.toByteArray(Charsets.UTF_8))
        verifier.verify(sigBytes)
    }.getOrDefault(false)

    private fun isAllowedDownloadUrl(
        rawUrl: String,
        allowedHosts: Set<String>,
        allowInsecureLoopback: Boolean,
    ): Boolean {
        val url = rawUrl.toHttpUrlOrNull() ?: return false
        if (url.username.isNotEmpty() || url.password.isNotEmpty() || url.fragment != null) return false
        val host = url.host.lowercase()
        val isLoopback = host == "localhost" || host == "127.0.0.1" || host == "::1"
        val schemeOk = url.scheme == "https" || (allowInsecureLoopback && url.scheme == "http" && isLoopback)
        return schemeOk && (host in allowedHosts || (allowInsecureLoopback && isLoopback))
    }

    /**
     * Verifies a signed Fusebox Android update manifest and returns [AppUpdateInfo] if it names
     * a version strictly newer than [currentVersion]. Throws [IllegalStateException] if the
     * manifest is malformed, unsigned, tampered, or points to an untrusted download URL.
     */
    fun pickUpdate(
        manifestJson: String,
        currentVersion: String,
        trustedKeys: Map<String, String> = DEFAULT_TRUSTED_KEYS,
        allowedDownloadHosts: Set<String> = DEFAULT_ALLOWED_DOWNLOAD_HOSTS,
        allowInsecureLoopback: Boolean = false,
    ): AppUpdateInfo? {
        val current = AppVersion.parse(currentVersion) ?: return null
        val envelope = FuseboxJson.decodeFromString(SignedUpdateManifestDto.serializer(), manifestJson)
        if (envelope.schema != 1) error("Unsupported update manifest schema (${envelope.schema})")
        val pubKey = trustedKeys[envelope.keyId]
            ?: error("Unknown update signing key (${envelope.keyId})")
        if (envelope.payload.isBlank() || envelope.signature.isBlank()) {
            error("Update manifest is missing its signature")
        }
        if (!verifySignature(envelope.payload, envelope.signature, pubKey)) {
            error("Update manifest signature check failed")
        }

        val payload = FuseboxJson.decodeFromString(AndroidManifestPayloadDto.serializer(), envelope.payload)
        val parsed = AppVersion.parse(payload.version)
            ?: error("Update manifest has an invalid version (${payload.version})")
        if (!isAllowedDownloadUrl(payload.downloadUrl, allowedDownloadHosts, allowInsecureLoopback)) {
            error("Update download URL is outside trusted hosts")
        }
        if (payload.sizeBytes <= 0L) error("Update manifest has an invalid file size")
        if (parsed <= current) return null

        return AppUpdateInfo(
            version = parsed.toString(),
            tagName = payload.tagName.ifBlank { "android-v$parsed" },
            downloadUrl = payload.downloadUrl,
            sizeBytes = payload.sizeBytes,
            expectedSha256 = normalizeSha256(payload.sha256),
            releaseNotes = payload.releaseNotes?.trim()?.takeIf { it.isNotEmpty() },
            htmlUrl = payload.htmlUrl?.trim()?.takeIf { it.isNotEmpty() },
        )
    }
}

/**
 * Checks the signed Fusebox Android manifest (`download.cybex.net`) for newer sideload APKs,
 * verifies its ECDSA P-256 signature, downloads the APK with SHA-256 verification, checks it is
 * Fusebox signed with the installed app's key, and installs it through [SelfInstaller]. With
 * automatic updates on (the default), it does all of that by itself: when the app comes to the
 * foreground and every 6 hours in the background ([UpdateWorker]). Automatically disabled on
 * Google Play installs and Play Store builds.
 */
class AppUpdater(
    context: Context,
    private val storage: SecureStorage,
    private val releasesUrl: String = DEFAULT_RELEASES_URL,
    private val currentVersion: String = BuildConfig.VERSION_NAME,
    selfUpdateEnabled: Boolean = BuildConfig.SELF_UPDATE_ENABLED,
    private val trustedKeys: Map<String, String> = ReleasePicker.DEFAULT_TRUSTED_KEYS,
    private val allowedDownloadHosts: Set<String> = ReleasePicker.DEFAULT_ALLOWED_DOWNLOAD_HOSTS,
    private val allowInsecureLoopback: Boolean = false,
) {
    private val appContext = context.applicationContext
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val http = OkHttpClient.Builder()
        .connectTimeout(15, TimeUnit.SECONDS)
        .readTimeout(60, TimeUnit.SECONDS)
        .followRedirects(true)
        .build()

    private val supported: Boolean = selfUpdateEnabled && !isPlayStoreInstall(appContext)
    private val _state = MutableStateFlow(
        UpdateUiState(
            supported = supported,
            autoUpdate = storage.autoUpdate,
            dismissedVersion = storage.dismissedUpdateVersion,
        ),
    )
    val state: StateFlow<UpdateUiState> = _state.asStateFlow()

    /** One check, download or install at a time (foreground, background job and taps). */
    private val busy = Mutex()
    private var downloadJob: Job? = null
    private var downloadedApkFile: File? = null

    fun checkOnForeground() {
        if (!supported) return
        val now = System.currentTimeMillis()
        if (now - storage.lastUpdateCheckMs < CHECK_INTERVAL_MS) return
        scope.launch { autoUpdate() }
    }

    fun setAutoUpdate(on: Boolean) {
        storage.autoUpdate = on
        _state.update { it.copy(autoUpdate = on) }
        if (on) {
            storage.lastUpdateCheckMs = 0L
            scope.launch { autoUpdate() }
        }
    }

    /**
     * Checks for a newer release and, with automatic updates on, downloads and installs it.
     * Returns what happened, for logs and tests.
     */
    suspend fun autoUpdate(): AutoUpdateOutcome {
        if (!supported) return AutoUpdateOutcome.UNSUPPORTED
        if (!busy.tryLock()) return AutoUpdateOutcome.BUSY
        try {
            val update = check(manual = false) ?: return AutoUpdateOutcome.UP_TO_DATE
            if (!storage.autoUpdate) return AutoUpdateOutcome.OFF
            // Never install by itself what it can't check: the release must name its SHA-256.
            if (update.expectedSha256 == null) return AutoUpdateOutcome.NO_CHECKSUM
            val now = System.currentTimeMillis()
            if (storage.autoUpdateFailedVersion == update.version && now - storage.autoUpdateFailedAtMs < RETRY_AFTER_FAILURE_MS) {
                return AutoUpdateOutcome.FAILED_RECENTLY
            }
            if (!SelfInstaller.canInstall(appContext)) {
                if (storage.permissionPromptedVersion != update.version) {
                    storage.permissionPromptedVersion = update.version
                    SelfInstaller.notifyPermissionNeeded(appContext, update.version)
                }
                return AutoUpdateOutcome.NEEDS_PERMISSION
            }
            val apk = try {
                download(update)
            } catch (ce: CancellationException) {
                throw ce
            } catch (e: Exception) {
                failed(update.version, e.message ?: "Download failed")
                return AutoUpdateOutcome.FAILED
            }
            return if (install(apk, update.version)) AutoUpdateOutcome.INSTALLING else AutoUpdateOutcome.FAILED
        } finally {
            busy.unlock()
        }
    }

    suspend fun checkForUpdates(manual: Boolean = true): AppUpdateInfo? {
        if (!supported) return null
        if (!busy.tryLock()) return _state.value.available
        try {
            return check(manual)
        } finally {
            busy.unlock()
        }
    }

    private suspend fun check(manual: Boolean): AppUpdateInfo? {
        _state.update {
            it.copy(
                checking = true,
                error = if (manual) null else it.error,
                statusMessage = if (manual) null else it.statusMessage,
            )
        }
        return try {
            val body = withContext(Dispatchers.IO) { fetchReleasesJson() }
            storage.lastUpdateCheckMs = System.currentTimeMillis()
            val update = ReleasePicker.pickUpdate(
                manifestJson = body,
                currentVersion = currentVersion,
                trustedKeys = trustedKeys,
                allowedDownloadHosts = allowedDownloadHosts,
                allowInsecureLoopback = allowInsecureLoopback,
            )
            _state.update {
                it.copy(
                    checking = false,
                    available = update,
                    statusMessage = when {
                        update != null -> null
                        manual -> "Up to date"
                        else -> it.statusMessage
                    },
                    error = null,
                )
            }
            update
        } catch (ce: CancellationException) {
            _state.update { it.copy(checking = false) }
            throw ce
        } catch (e: Exception) {
            _state.update {
                it.copy(
                    checking = false,
                    error = if (manual) (e.message ?: "Could not check for updates") else it.error,
                )
            }
            null
        }
    }

    fun dismissBanner() {
        val ver = _state.value.available?.version ?: return
        storage.dismissedUpdateVersion = ver
        _state.update { it.copy(dismissedVersion = ver, needsInstallPermission = false) }
    }

    fun downloadAndInstall(activity: Activity) {
        val info = _state.value.available ?: return
        if (_state.value.downloading || _state.value.installing) return

        // If already downloaded and verified for this version, go straight to installing.
        val cached = downloadedApkFile
        if (cached != null && cached.isFile && _state.value.downloadedVersion == info.version) {
            triggerInstall(activity, cached, info.version)
            return
        }

        downloadJob?.cancel()
        downloadJob = scope.launch {
            if (!busy.tryLock()) return@launch
            val apk = try {
                download(info)
            } catch (ce: CancellationException) {
                throw ce
            } catch (e: Exception) {
                _state.update { it.copy(error = e.message ?: "Download failed") }
                null
            } finally {
                busy.unlock()
            }
            if (apk != null) triggerInstall(activity, apk, info.version)
        }
    }

    fun onResumeAfterPermission(activity: Activity) {
        if (!_state.value.needsInstallPermission) return
        val apk = downloadedApkFile ?: return
        if (!apk.isFile) return
        if (SelfInstaller.canInstall(appContext)) {
            _state.update { it.copy(needsInstallPermission = false) }
            install(apk, _state.value.downloadedVersion ?: return, activity)
        }
    }

    /** [SelfInstaller.StatusReceiver]: Android did not install it (null: the user said no). */
    fun onInstallFailed(message: String?) {
        _state.update {
            it.copy(
                installing = false,
                error = message ?: it.error,
                statusMessage = if (message == null) "Install cancelled" else it.statusMessage,
            )
        }
    }

    internal suspend fun downloadApkForTest(info: AppUpdateInfo): File =
        withContext(Dispatchers.IO) { downloadApk(info) }

    fun setDemoAvailable(info: AppUpdateInfo?) {
        _state.update {
            it.copy(
                supported = true,
                available = info,
                dismissedVersion = null,
                error = null,
                statusMessage = null,
            )
        }
    }

    private suspend fun download(info: AppUpdateInfo): File {
        _state.update {
            it.copy(downloading = true, downloadProgress = 0f, error = null, statusMessage = null, needsInstallPermission = false)
        }
        try {
            val apk = withContext(Dispatchers.IO) { downloadApk(info) }
            downloadedApkFile = apk
            _state.update { it.copy(downloading = false, downloadProgress = 1f, downloadedVersion = info.version) }
            return apk
        } catch (e: Throwable) {
            _state.update { it.copy(downloading = false) }
            throw e
        }
    }

    private fun failed(version: String, message: String) {
        storage.autoUpdateFailedVersion = version
        storage.autoUpdateFailedAtMs = System.currentTimeMillis()
        _state.update { it.copy(downloading = false, installing = false, error = message) }
    }

    /**
     * Checks the download and hands it to [SelfInstaller]. With [activity] (a tap), falls back to
     * Android's installer screen if a session can't be used.
     */
    private fun install(apk: File, version: String, activity: Activity? = null): Boolean {
        SelfInstaller.problemWith(appContext, apk)?.let { problem ->
            failed(version, problem)
            apk.delete()
            return false
        }
        _state.update { it.copy(installing = true, error = null, statusMessage = "Installing $version…") }
        return try {
            SelfInstaller.install(appContext, apk, version, storage)
            true
        } catch (e: Exception) {
            if (activity != null && launchInstallerIntent(activity, apk)) {
                _state.update { it.copy(installing = false, statusMessage = null) }
                true
            } else {
                failed(version, e.message ?: "Could not install $version")
                false
            }
        }
    }

    private fun fetchReleasesJson(): String {
        val cachedEtag = storage.updateManifestEtag
        val cachedBody = storage.updateManifestBody
        val reqBuilder = Request.Builder()
            .url(releasesUrl)
            .header("Accept", "application/json")
            .header("User-Agent", "Fusebox-Android/$currentVersion")
            .get()
        if (!cachedEtag.isNullOrBlank() && !cachedBody.isNullOrBlank()) {
            reqBuilder.header("If-None-Match", cachedEtag)
        }
        http.newCall(reqBuilder.build()).execute().use { resp ->
            if (resp.code == 304 && !cachedBody.isNullOrBlank()) {
                return cachedBody
            }
            if (!resp.isSuccessful) error("Update server returned HTTP ${resp.code}")
            val body = resp.body ?: error("Empty response from update server")
            val bytes = body.source().use { source ->
                if (source.request(MAX_MANIFEST_BYTES + 1L)) {
                    error("Update manifest exceeds size limit")
                }
                source.readByteArray()
            }
            val text = bytes.toString(Charsets.UTF_8)
            val etag = resp.header("ETag")
            if (!etag.isNullOrBlank()) {
                storage.updateManifestEtag = etag
                storage.updateManifestBody = text
            }
            return text
        }
    }

    private fun downloadApk(info: AppUpdateInfo): File {
        val dir = File(appContext.cacheDir, "updates").apply { mkdirs() }
        // Clean older APKs first so cache stays tidy.
        dir.listFiles()?.forEach { f ->
            if (f.name != "fusebox-${info.version}.apk") f.delete()
        }
        val partFile = File(dir, "fusebox-${info.version}.apk.part")
        val finalFile = File(dir, "fusebox-${info.version}.apk")
        partFile.delete()

        val req = Request.Builder()
            .url(info.downloadUrl)
            .header("User-Agent", "Fusebox-Android/$currentVersion")
            .get()
            .build()

        http.newCall(req).execute().use { resp ->
            if (!resp.isSuccessful) error("Download failed (HTTP ${resp.code})")
            val body = resp.body ?: error("Empty APK download")
            val total = body.contentLength().takeIf { it > 0L } ?: info.sizeBytes
            val digest = MessageDigest.getInstance("SHA-256")
            var written = 0L
            val buf = ByteArray(16 * 1024)
            var lastReportedPct = -1

            body.byteStream().use { input ->
                FileOutputStream(partFile).use { output ->
                    while (true) {
                        val read = input.read(buf)
                        if (read <= 0) break
                        output.write(buf, 0, read)
                        digest.update(buf, 0, read)
                        written += read
                        if (total > 0L) {
                            val progress = (written.toFloat() / total.toFloat()).coerceIn(0f, 1f)
                            val pct = (progress * 100).toInt()
                            if (pct != lastReportedPct) {
                                lastReportedPct = pct
                                _state.update { it.copy(downloadProgress = progress) }
                            }
                        } else {
                            _state.update { it.copy(downloadProgress = -1f) }
                        }
                    }
                    output.flush()
                }
            }

            if (written == 0L) {
                partFile.delete()
                error("Downloaded APK is empty")
            }

            val expected = info.expectedSha256?.lowercase()
            if (expected != null) {
                val actual = digest.digest().joinToString("") { "%02x".format(it) }
                if (actual != expected) {
                    partFile.delete()
                    error("APK checksum mismatch — download rejected")
                }
            }
        }

        finalFile.delete()
        if (!partFile.renameTo(finalFile)) {
            partFile.copyTo(finalFile, overwrite = true)
            partFile.delete()
        }
        return finalFile
    }

    private fun triggerInstall(activity: Activity, apkFile: File, version: String) {
        if (!SelfInstaller.canInstall(appContext)) {
            _state.update {
                it.copy(
                    needsInstallPermission = true,
                    statusMessage = "Allow “Install unknown apps” for Fusebox, then return here.",
                )
            }
            val intent = Intent(
                Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                Uri.parse("package:${appContext.packageName}"),
            )
            runCatching { activity.startActivity(intent) }
            return
        }
        install(apkFile, version, activity)
    }

    /** Android's own installer screen, for when a session can't be used. */
    private fun launchInstallerIntent(activity: Activity, apkFile: File): Boolean {
        val uri = FileProvider.getUriForFile(
            appContext,
            "${appContext.packageName}.fileprovider",
            apkFile,
        )
        val intent = Intent(Intent.ACTION_VIEW).apply {
            setDataAndType(uri, APK_MIME_TYPE)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        return runCatching { activity.startActivity(intent) }.onFailure { err ->
            _state.update { it.copy(error = err.message ?: "Could not open installer") }
        }.isSuccess
    }

    companion object {
        /** Signed update manifest URL, or `-PfuseboxReleasesUrl` for a test build. */
        val DEFAULT_RELEASES_URL: String = BuildConfig.RELEASES_URL
        private const val MAX_MANIFEST_BYTES = 256 * 1024
        private const val APK_MIME_TYPE = "application/vnd.android.package-archive"
        private const val PLAY_STORE_PACKAGE = "com.android.vending"
        internal const val CHECK_INTERVAL_MS = 6L * 60L * 60L * 1000L // 6 hours
        /** A version that failed to download or install is tried again after a day. */
        private const val RETRY_AFTER_FAILURE_MS = 24L * 60L * 60L * 1000L

        fun isPlayStoreInstall(context: Context): Boolean = runCatching {
            val installer = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                context.packageManager.getInstallSourceInfo(context.packageName).installingPackageName
            } else {
                @Suppress("DEPRECATION")
                context.packageManager.getInstallerPackageName(context.packageName)
            }
            installer == PLAY_STORE_PACKAGE
        }.getOrDefault(false)

        /** Whether this build and install update themselves at all. */
        fun selfUpdateSupported(context: Context): Boolean =
            BuildConfig.SELF_UPDATE_ENABLED && !isPlayStoreInstall(context)
    }
}

/** What one automatic update run did. */
enum class AutoUpdateOutcome { UNSUPPORTED, BUSY, UP_TO_DATE, OFF, NO_CHECKSUM, FAILED_RECENTLY, NEEDS_PERMISSION, FAILED, INSTALLING }
