package cz.k4.salamander

import android.os.FileObserver
import java.io.File
import java.io.IOException
import java.util.concurrent.CopyOnWriteArraySet
import java.util.concurrent.Executors

/**
 * Shares one observer of a directory among all who show it. The system has a single one for each
 * directory: another would silence the first, and stopping either of them would stop both.
 *
 * Everything but the changes themselves is to be called from one thread.
 */
class Watchers<T>(
    /** Different paths may lead to one directory. */
    private val resolve: (String) -> String,
    private val start: (String, () -> Unit) -> T,
    private val stop: (T) -> Unit,
) {
    private inner class Shared(directory: String) {
        /** Changes come from another thread. */
        val listeners = CopyOnWriteArraySet<() -> Unit>()

        /** Held here, the system itself would let it go. */
        val observer = start(directory) { listeners.forEach { it() } }
    }

    private val shared = HashMap<String, Shared>()

    /** The names under which they are known in [shared]; a link may lead elsewhere later. */
    private val places = HashMap<() -> Unit, String>()

    fun add(directory: String, listener: () -> Unit) {
        remove(listener)
        val place = resolve(directory)
        shared.getOrPut(place) { Shared(place) }.listeners.add(listener)
        places[listener] = place
    }

    fun remove(listener: () -> Unit) {
        val place = places.remove(listener) ?: return
        val left = shared[place] ?: return
        left.listeners.remove(listener)
        if (left.listeners.isNotEmpty()) return
        shared.remove(place)
        stop(left.observer)
    }
}

/** Tells the panels of all windows about changes made by other applications. */
object Watch {
    private const val CHANGES = FileObserver.CREATE or FileObserver.DELETE or FileObserver.MOVED_FROM or FileObserver.MOVED_TO or
        FileObserver.CLOSE_WRITE or FileObserver.ATTRIB

    /** A slow disk must not stop the application. */
    private val thread = Executors.newSingleThreadExecutor { work -> Thread(work, "watch").apply { isDaemon = true } }

    private val watchers = Watchers<FileObserver>(
        { directory ->
            try {
                File(directory).canonicalPath
            } catch (_: IOException) {
                directory
            }
        },
        { directory, changed ->
            @Suppress("DEPRECATION") // The other constructor needs Android 10.
            object : FileObserver(directory, CHANGES) {
                override fun onEvent(event: Int, name: String?) {
                    if (name != null) changed()
                }
            }.apply { startWatching() }
        },
        { it.stopWatching() },
    )

    /** Calls `listener` in another thread after every change in the directory. */
    fun add(directory: String, listener: () -> Unit) = thread.execute { watchers.add(directory, listener) }

    fun remove(listener: () -> Unit) = thread.execute { watchers.remove(listener) }
}
