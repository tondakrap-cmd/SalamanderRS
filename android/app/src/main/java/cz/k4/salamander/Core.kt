package cz.k4.salamander

import java.io.File

/** The Rust core (src/android.rs, src/mobile.rs). Answers are fields separated by NUL. */
object Core {
    interface Callback {
        fun progress(path: String, done: Long, total: Long): Int

        /** Returns one of the constants below. */
        fun conflict(source: String, target: String): Int
    }

    const val SKIP = 0
    const val OVERWRITE = 1
    const val SKIP_ALL = 2
    const val OVERWRITE_ALL = 3
    const val ABORT = 4

    init {
        System.loadLibrary("salamander_rs")
    }

    @JvmStatic external fun init(temp: String): String
    @JvmStatic external fun list(path: String, hidden: Boolean): String
    @JvmStatic external fun run(job: String, sources: Array<String>, target: String, option: String, callback: Callback): String
    @JvmStatic external fun find(root: String, mask: String, content: String, hidden: Boolean, callback: Callback): String
    @JvmStatic external fun measure(sources: Array<String>): String
    @JvmStatic external fun cancel()
    @JvmStatic external fun create(path: String, directory: Boolean): String
    @JvmStatic external fun rename(old: String, new: String): String
    @JvmStatic external fun extractToTemp(path: String): String
}

class Entry(
    val path: String,
    val name: String,
    val kind: Char,
    val size: Long,
    /** Seconds since 1970; null when unknown. */
    val modified: Long?,
    val permissions: String = "",
    val link: String = "",
) {
    val isDirectory get() = kind == 'd' || kind == 'L'
    val isArchive get() = kind == 'a'
    val extension get() = if (isDirectory) "" else name.substringAfterLast('.', "").lowercase()
}

class Listing(
    val error: String,
    val note: String,
    val free: Long?,
    val entries: List<Entry>,
    /** The directory is an archive or lies in one. */
    val inArchive: Boolean = false,
) {
    companion object {
        /** Asks the disk; like all of this object not for the UI thread. */
        private fun isInArchive(path: String): Boolean {
            var file = File(path)
            while (!file.exists()) file = file.parentFile ?: return false
            return file.isFile
        }

        fun read(path: String, hidden: Boolean): Listing {
            val fields = Core.list(path, hidden).split('\u0000')
            val base = if (path == "/") "/" else "$path/"
            val entries = (4 until fields.size step 6).map { at ->
                Entry(
                    base + fields[at], fields[at], fields[at + 1][0], fields[at + 2].toLong(),
                    fields[at + 3].toLongOrNull(), fields[at + 4], fields[at + 5],
                )
            }
            return Listing(fields[0], fields[1], fields[2].toLongOrNull(), entries, isInArchive(path))
        }
    }
}

fun parentOf(path: String): String? = if (path == "/") null else path.substringBeforeLast('/').ifEmpty { "/" }

fun nameOf(path: String): String = path.substringAfterLast('/').ifEmpty { "/" }

fun join(directory: String, name: String) = if (directory == "/") "/$name" else "$directory/$name"
