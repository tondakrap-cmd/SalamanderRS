package cz.k4.salamander

import java.io.File

/** The Rust core (src/android.rs, src/mobile.rs). Answers are fields separated by NUL. */
object Core {
    interface Callback {
        /** `remaining` is a text to show, or empty. */
        fun progress(path: String, remaining: String, done: Long, total: Long): Int

        /** The data does not seem to fit; returns 1 to go on. */
        fun lowSpace(needed: Long, available: Long): Int

        /** Returns one of the constants below. */
        fun conflict(source: String, target: String): Int
    }

    const val SKIP = 0
    const val OVERWRITE = 1
    const val SKIP_ALL = 2
    const val OVERWRITE_ALL = 3
    const val ABORT = 4
    const val KEEP_BOTH = 5
    const val KEEP_BOTH_ALL = 6

    init {
        System.loadLibrary("salamander_rs")
    }

    /** `accounts` is the file with the cloud accounts; those with servers are next to it. */
    @JvmStatic private external fun init(temp: String, accounts: String): String

    /** Version of the core; set by [start]. */
    var version = ""
        private set

    /**
     * Once for the whole process: it deletes temporary files, which another window may be using.
     * Returns whether this was the first call.
     */
    fun start(temp: String, accounts: String): Boolean {
        if (version.isNotEmpty()) return false
        version = init(temp, accounts)
        return true
    }

    @JvmStatic external fun list(path: String, hidden: Boolean): String
    @JvmStatic external fun run(job: String, sources: Array<String>, target: String, option: String, callback: Callback): String
    @JvmStatic external fun find(root: String, mask: String, content: String, hidden: Boolean, callback: Callback): String
    @JvmStatic external fun measure(sources: Array<String>): String
    @JvmStatic private external fun cancelJob()
    @JvmStatic external fun create(path: String, directory: Boolean): String
    @JvmStatic external fun rename(old: String, new: String): String
    @JvmStatic external fun extractToTemp(path: String): String

    // Reading and editing of text and marking, see src/mobile.rs for the answers.
    @JvmStatic external fun view(path: String, form: String, end: Boolean): String
    @JvmStatic external fun openText(path: String): String
    @JvmStatic external fun saveText(path: String, text: String, format: String, expected: String): String
    @JvmStatic external fun version(path: String): String
    @JvmStatic external fun matching(mask: String, names: Array<String>): String
    @JvmStatic external fun compare(left: Array<String>, right: Array<String>): String

    // Size maps, see src/size_map.rs for the answers. The scan and the layout are not for the UI thread.
    @JvmStatic external fun openMap(id: String): String
    @JvmStatic external fun scanMap(id: String, path: String): String
    @JvmStatic external fun closeMap(id: String): String
    @JvmStatic external fun layoutMap(id: String, shown: String, width: Float, height: Float, line: Float, unit: Float): String

    // Cloud accounts, see src/mobile.rs for the answers.
    @JvmStatic external fun stat(path: String): String
    @JvmStatic external fun cloudAccounts(): String
    @JvmStatic external fun changeAccount(job: String, arguments: Array<String>): String
    @JvmStatic external fun startSignIn(kind: String, name: String): String
    @JvmStatic external fun finishSignIn(): String

    // Servers with SFTP, see src/mobile.rs for the answers.
    @JvmStatic external fun servers(): String
    @JvmStatic external fun changeServer(job: String, arguments: Array<String>): String
    @JvmStatic external fun enterServer(id: String): String

    fun cancel() {
        cancelJob()
        Net.interruptJob()
    }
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

/** Whether two lists of a directory tell the same about its files, in any order. */
fun hasSameFiles(old: List<Entry>, new: List<Entry>): Boolean {
    fun told(entries: List<Entry>) = entries.associate { it.name to Triple(it.kind, it.size, it.modified) }
    return old.size == new.size && told(old) == told(new)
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
            if (isRemote(path)) return false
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

private val remotePath = Regex("(onedrive|gdrive|sftp|smb)://[^/]*(/.*)?", RegexOption.DOT_MATCHES_ALL)

/**
 * On a remote drive: `onedrive://account/path`, `gdrive://account/path`, `sftp://server/path`
 * or `smb://server/path`.
 */
fun isRemote(path: String) = remotePath.matches(path)

/** A server, which has no trash and may ask for a password. */
fun isServer(path: String) = isRemote(path) && (path.startsWith("sftp://") || path.startsWith("smb://"))

/** The trash of this application, see src/trashcan.rs. */
object Trash {
    private const val DIRECTORY = ".SalamanderRS-Trash"

    /** What was deleted from the storage `root`. */
    fun of(root: String) = "$root/$DIRECTORY/files"

    fun contains(path: String) = !isRemote(path) && "/$DIRECTORY/" in "$path/"

    /** The storage whose trash contains `path`. */
    fun storageOf(path: String) = path.substringBefore("/$DIRECTORY/")
}

/** `null` for the root of the storage or of a remote drive. */
fun parentOf(path: String): String? = when {
    path == "/" || remotePath.matchEntire(path)?.groupValues?.get(2)?.isEmpty() == true -> null
    else -> path.substringBeforeLast('/').ifEmpty { "/" }
}

fun nameOf(path: String): String = path.substringAfterLast('/').ifEmpty { "/" }

fun join(directory: String, name: String) = if (directory == "/") "/$name" else "$directory/$name"
