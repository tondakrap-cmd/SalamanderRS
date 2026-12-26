package cz.k4.salamander

import android.annotation.SuppressLint
import android.app.Activity
import android.app.AlertDialog
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.view.Gravity
import android.view.View
import android.widget.Button
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import org.json.JSONException
import org.json.JSONObject
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.net.HttpURLConnection
import java.net.URL
import java.security.MessageDigest
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.concurrent.thread

private const val REPOSITORY = "tondakrap-cmd/SalamanderRS"

/**
 * SHA-256 of the certificate the releases are signed with. Android installs an update only over
 * a package with the same one. release.yml compares it with the key it signs with.
 */
private const val RELEASE_CERTIFICATE = "7bb42be1cf4e5698e28feb08789b5d3ee7ef83a77a43e05e9f93fe4ddf2a4e68"

private const val CHECK_INTERVAL = 24 * 60 * 60 * 1000L

/** A package larger than this is not a package of this application. */
private const val MAX_SIZE = 1L shl 30

/** Three numbers; the version becomes a part of addresses and file names. */
class Version private constructor(private val numbers: List<Int>) : Comparable<Version> {
    override fun compareTo(other: Version) =
        numbers.zip(other.numbers) { mine, theirs -> mine.compareTo(theirs) }.firstOrNull { it != 0 } ?: 0

    override fun toString() = numbers.joinToString(".")

    companion object {
        private val FORMAT = Regex("[0-9]{1,6}\\.[0-9]{1,6}\\.[0-9]{1,6}")

        fun parse(text: String) = if (FORMAT.matches(text)) Version(text.split('.').map { it.toInt() }) else null
    }
}

private fun ByteArray.hex() = joinToString("") { "%02x".format(it) }

/** Whether this package is signed as the releases are, so that they can be installed over it. */
@Suppress("DEPRECATION")
@SuppressLint("PackageManagerGetSignatures") // There is no other way before Android 9.
private fun isRelease(context: Context): Boolean {
    val signatures = if (Build.VERSION.SDK_INT >= 28) {
        val info = context.packageManager.getPackageInfo(context.packageName, PackageManager.GET_SIGNING_CERTIFICATES)
        info.signingInfo?.apkContentsSigners
    } else {
        context.packageManager.getPackageInfo(context.packageName, PackageManager.GET_SIGNATURES).signatures
    }
    return isReleaseCertificate(signatures.orEmpty().map { it.toByteArray() })
}

internal fun isReleaseCertificate(certificates: List<ByteArray>) =
    certificates.singleOrNull()?.let { MessageDigest.getInstance("SHA-256").digest(it).hex() } == RELEASE_CERTIFICATE

/**
 * Saves `input` as `target` if it has the expected size and digest; false when cancelled.
 * Until it is whole and checked it is in another file, which never stays behind.
 */
internal fun receive(
    input: InputStream,
    target: File,
    size: Long,
    sha256: String,
    cancelled: () -> Boolean,
    progress: (Long, Long) -> Unit,
): Boolean {
    val part = File(target.path + ".part")
    val digest = MessageDigest.getInstance("SHA-256")
    var done = 0L
    try {
        part.outputStream().use { output ->
            val buffer = ByteArray(1 shl 16)
            while (done <= size) {
                if (cancelled()) return false
                val read = input.read(buffer)
                if (read < 0) break
                done += read
                digest.update(buffer, 0, read)
                output.write(buffer, 0, read)
                progress(done, size)
            }
        }
        if (done != size || digest.digest().hex() != sha256) {
            throw IOException("Stažený balíček je poškozený, nesouhlasí kontrolní součet. Zkuste to znovu.")
        }
        if (cancelled()) return false
        if (!part.renameTo(target)) throw IOException("Stažený balíček nejde uložit.")
        return true
    } finally {
        part.delete()
    }
}

/** The last release on GitHub. Like all of the network not for the UI thread. */
class Release private constructor(val version: Version, val notes: String, private val size: Long, private val sha256: String) {
    val page get() = "https://github.com/$REPOSITORY/releases/tag/v$version"
    val hasPackage get() = size > 0

    /** Downloads the package and checks it; false when cancelled. */
    fun download(target: File, cancelled: () -> Boolean, progress: (Long, Long) -> Unit) =
        connect("https://github.com/$REPOSITORY/releases/download/v$version/${packageName(version)}") { connection ->
            receive(connection.inputStream, target, size, sha256, cancelled, progress)
        }

    companion object {
        /** As published by .github/workflows/release.yml. */
        fun packageName(version: Version) = "salamander-rs-$version.apk"

        fun latest(): Release {
            val answer = connect("https://api.github.com/repos/$REPOSITORY/releases/latest") { connection ->
                connection.inputStream.bufferedReader().readText()
            }
            return try {
                parse(answer)
            } catch (_: JSONException) {
                null
            } ?: throw IOException("GitHub poslal nečekanou odpověď.")
        }

        private fun parse(answer: String): Release? {
            val release = JSONObject(answer)
            val version = Version.parse(release.getString("tag_name").removePrefix("v")) ?: return null
            val assets = release.getJSONArray("assets")
            val asset = (0 until assets.length()).map { assets.getJSONObject(it) }.find { it.getString("name") == packageName(version) }
            val digest = asset?.optString("digest").orEmpty()
            // Without a digest the package could not be checked.
            val size = asset?.getLong("size")?.takeIf { digest.startsWith("sha256:") && it <= MAX_SIZE } ?: 0
            return Release(version, plainNotes(release.optString("body")), size, digest.removePrefix("sha256:").lowercase())
        }

        /** The news without the instructions for installation above them and without Markdown. */
        private fun plainNotes(body: String): String {
            val news = body.indexOf("## Co je nového").let { if (it < 0) body else body.substring(it) }
            return news.lines().joinToString("\n") { line ->
                val text = line.trimStart('#').replace("**", "").replace("`", "")
                if (text.startsWith("- ")) "• ${text.drop(2)}" else text.trim()
            }.trim()
        }

        private inline fun <T> connect(address: String, read: (HttpURLConnection) -> T): T {
            val connection = URL(address).openConnection() as HttpURLConnection
            connection.connectTimeout = 20_000
            connection.readTimeout = 30_000
            try {
                if (connection.responseCode != 200) throw IOException("GitHub odpověděl chybou ${connection.responseCode}.")
                return read(connection)
            } finally {
                connection.disconnect()
            }
        }
    }
}

/** Finds new versions on GitHub, announces them above the panels and hands them to the installer of Android. */
class Updates(private val activity: Activity, version: String, private val jobs: JobRunner, private val waiting: Waiting) {
    private val current = Version.parse(version)
    private val preferences = activity.getSharedPreferences("updates", Activity.MODE_PRIVATE)
    private val directory = File(activity.cacheDir, "update")
    private var strip: LinearLayout? = null
    private var checking = false

    /** Looks for new versions by itself, once a day. */
    var automatic: Boolean
        get() = preferences.getBoolean("automatic", true)
        set(value) {
            preferences.edit().putBoolean("automatic", value).apply()
            announce()
            checkWhenDue()
        }

    private val found get() = Version.parse(preferences.getString("found", null).orEmpty())?.takeIf { isNew(it) }

    private fun isNew(version: Version) = current != null && version > current

    private fun dp(value: Int) = (value * activity.resources.displayMetrics.density).toInt()

    private fun toast(text: String) = Toast.makeText(activity, text, Toast.LENGTH_LONG).show()

    /** The announcement; each layout of the activity gets a new one. */
    fun strip(): View {
        val strip = LinearLayout(activity).apply {
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(16), 0, dp(8), 0)
            setBackgroundColor(activity.getColor(R.color.active))
            addView(TextView(activity).apply { setTextColor(activity.getColor(R.color.text)) }, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
            addView(Button(activity, null, android.R.attr.borderlessButtonStyle).apply {
                text = "Zobrazit"
                isAllCaps = false
                setTextColor(activity.getColor(R.color.accent))
                setOnClickListener { check() }
            })
        }
        this.strip = strip
        announce()
        return strip
    }

    private fun announce() {
        val version = found?.takeIf { automatic }
        val strip = strip ?: return
        strip.visibility = if (version == null) View.GONE else View.VISIBLE
        (strip.getChildAt(0) as TextView).text = "Je k dispozici verze $version."
    }

    private fun remember(release: Release) {
        preferences.edit().putString("found", release.version.toString()).putLong("checked", System.currentTimeMillis()).apply()
        announce()
    }

    /** Failures are not reported, the phone may be offline. */
    fun checkWhenDue() {
        // A time in the future comes from a clock that was wrong.
        val age = System.currentTimeMillis() - preferences.getLong("checked", 0)
        if (!automatic || checking || jobs.isBusy || age in 0 until CHECK_INTERVAL) return
        checking = true
        thread(name = "update") {
            // The package that installed this version, an older one or what was left of a download.
            directory.listFiles()?.filter { file ->
                Version.parse(file.name.removePrefix("salamander-rs-").removeSuffix(".apk"))?.let { isNew(it) } != true
            }?.forEach { it.delete() }
            val release = try {
                Release.latest()
            } catch (_: IOException) {
                null
            }
            activity.runOnUiThread {
                checking = false
                if (release != null && !activity.isDestroyed) remember(release)
            }
        }
    }

    /** Asked for by the user: always says how it ended. */
    fun check() {
        val find = {
            try {
                Result.success(Release.latest())
            } catch (error: IOException) {
                Result.failure(error)
            }
        }
        waiting.run("Zjišťuji, jestli je nová verze…", true, find) { result ->
            result.fold({ release ->
                remember(release)
                if (isNew(release.version)) offer(release) else toast("Máte nejnovější verzi ($current).")
            }) { toast("Spojení s GitHubem selhalo. ${it.message.orEmpty()}") }
        }
    }

    private fun offer(release: Release) {
        val possible = isRelease(activity)
        val explanation = if (possible) "" else {
            " Tato kopie není podepsaná jako oficiální vydání, takže ji Android nedovolí aktualizovat. " +
                "Novou verzi najdete na stránce vydání."
        }
        val dialog = AlertDialog.Builder(activity)
            .setTitle("Nová verze ${release.version}")
            .setMessage("Nyní používáte verzi $current.$explanation\n\n${release.notes}")
            .setNegativeButton("Později", null)
        // Only one of them, three buttons do not fit on a phone.
        if (possible && release.hasPackage) {
            dialog.setPositiveButton("Aktualizovat") { _, _ -> download(release) }
        } else {
            dialog.setPositiveButton("Stránka vydání") { _, _ -> start(Intent(Intent.ACTION_VIEW, Uri.parse(release.page))) }
        }
        dialog.show()
    }

    private fun download(release: Release) {
        val target = File(directory, Release.packageName(release.version))
        val cancelled = AtomicBoolean()
        jobs.start("Stahování nové verze", { callback ->
            try {
                directory.deleteRecursively()
                directory.mkdirs()
                release.download(target, cancelled::get) { done, total -> callback.progress(target.path, "", done, total) }
                ""
            } catch (error: IOException) {
                error.message ?: error.toString()
            }
        }, cancel = { cancelled.set(true) }) { answer ->
            val error = answer.joinToString(" ").trim()
            when {
                // Also when the cancel came after the download had ended.
                cancelled.get() -> {
                    target.delete()
                    toast("Zrušeno")
                }
                error.isEmpty() -> install(target)
                else -> toast(error)
            }
        }
    }

    /** Android asks the user itself, the first time also for the permission to install from here. */
    private fun install(file: File) = start(
        Intent(Intent.ACTION_VIEW)
            .setDataAndType(SharedFiles.uri(activity.packageName, file.path), "application/vnd.android.package-archive")
            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION),
    )

    private fun start(intent: Intent) {
        try {
            activity.startActivity(intent)
        } catch (_: ActivityNotFoundException) {
            toast("V telefonu chybí aplikace, která by to otevřela.")
        }
    }
}
