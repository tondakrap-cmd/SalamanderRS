package cz.k4.salamander

import android.content.ContentResolver
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.OpenableColumns
import java.io.File
import java.io.IOException
import java.util.concurrent.atomic.AtomicBoolean

/** Files that other applications hand over by sharing or dragging. */
object Received {
    /** What was shared to the application, empty for other intents. */
    fun of(intent: Intent?): List<Uri> = when (intent?.action) {
        Intent.ACTION_SEND -> listOfNotNull(
            if (Build.VERSION.SDK_INT >= 33) {
                intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
            } else {
                @Suppress("DEPRECATION")
                intent.getParcelableExtra(Intent.EXTRA_STREAM)
            },
        )
        Intent.ACTION_SEND_MULTIPLE -> if (Build.VERSION.SDK_INT >= 33) {
            intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri::class.java).orEmpty()
        } else {
            @Suppress("DEPRECATION")
            intent.getParcelableArrayListExtra<Uri>(Intent.EXTRA_STREAM).orEmpty()
        }
        else -> emptyList()
    }

    /** A name that cannot lead elsewhere. */
    fun safeName(name: String?, index: Int): String {
        val safe = name.orEmpty().replace('/', '_').filter { it >= ' ' }.trim()
        return if (safe.isEmpty() || safe == "." || safe == "..") "soubor ${index + 1}" else safe
    }

    /** Whether the address leads to our own provider. Android ignores the number of a user in front of `@`. */
    fun isOwn(authority: String?, packageName: String) =
        authority.orEmpty().substringAfterLast('@').equals("$packageName.files", ignoreCase = true)

    /**
     * Another application may only send its own files. Our provider would read for it also what
     * belongs to this application, such as the stored accounts.
     */
    private fun check(context: Context, uri: Uri) {
        if (uri.scheme != ContentResolver.SCHEME_CONTENT) throw IOException("neznámý druh adresy")
        if (isOwn(uri.authority, context.packageName)) throw IOException("soubor už je v tomto zařízení, zkopírujte ho v Salamanderovi")
    }

    private fun nameOf(context: Context, uri: Uri): String? = try {
        context.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { cursor ->
            if (cursor.moveToFirst()) cursor.getString(0) else null
        }
    } catch (_: RuntimeException) {
        null
    } ?: uri.lastPathSegment?.substringAfterLast('/')

    /**
     * Saves each file to its own directory in `temporary`, because their names may be the same, and
     * returns their paths.
     */
    fun save(context: Context, uris: List<Uri>, temporary: File, cancelled: AtomicBoolean, callback: Core.Callback): List<String> =
        uris.mapIndexedNotNull { index, uri ->
            if (cancelled.get()) return@mapIndexedNotNull null
            check(context, uri)
            val directory = File(temporary, index.toString())
            if (!directory.mkdirs()) throw IOException("do cílové složky nejde zapisovat")
            val file = File(directory, safeName(nameOf(context, uri), index))
            val input = try {
                context.contentResolver.openInputStream(uri)
            } catch (error: RuntimeException) {
                throw IOException("soubor nejde přečíst: ${error.message}")
            } ?: throw IOException("soubor nejde přečíst")
            input.use {
                file.outputStream().use { output ->
                    val buffer = ByteArray(1 shl 17)
                    while (!cancelled.get()) {
                        val read = input.read(buffer)
                        if (read < 0) break
                        output.write(buffer, 0, read)
                        callback.progress(file.path, "", 0, 0)
                    }
                }
            }
            file.path
        }
}

/** Files to be pasted; the same for all windows of the application. */
object FileClipboard {
    var paths: List<String> = emptyList()
        private set
    var cut = false
        private set

    fun put(paths: List<String>, cut: Boolean) {
        this.paths = paths
        this.cut = cut
    }
}
