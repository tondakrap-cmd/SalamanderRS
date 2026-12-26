package cz.k4.salamander

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class WatchTest {
    /** Like Android: the last observer of a directory replaces the others and stopping any stops it. */
    private class System {
        val observers = HashMap<String, () -> Unit>()
        val watchers = Watchers<String>(
            { it.replace("/sdcard", "/storage/emulated/0") },
            { directory, changed -> directory.also { observers[it] = changed } },
            { observers.remove(it) },
        )

        fun change(directory: String) = observers[directory]?.invoke()
    }

    private class Panel : () -> Unit {
        var changes = 0
        override fun invoke() {
            changes++
        }
    }

    private val system = System()
    private val left = Panel()
    private val right = Panel()

    @Test
    fun bothPanelsAreTold() {
        system.watchers.add("/storage/emulated/0/a", left)
        system.watchers.add("/sdcard/a", right)
        system.change("/storage/emulated/0/a")
        assertEquals(1 to 1, left.changes to right.changes)
    }

    @Test
    fun theOtherPanelIsToldAfterOneLeaves() {
        system.watchers.add("/a", left)
        system.watchers.add("/a", right)
        system.watchers.remove(right)
        system.watchers.add("/b", right)
        system.change("/a")
        assertEquals(1 to 0, left.changes to right.changes)
        system.change("/b")
        assertEquals(1 to 1, left.changes to right.changes)
    }

    @Test
    fun nothingIsWatchedForNobody() {
        system.watchers.add("/a", left)
        system.watchers.add("/a", right)
        // Without leaving the first one.
        system.watchers.add("/b", left)
        system.watchers.remove(right)
        system.watchers.remove(right)
        assertEquals(setOf("/b"), system.observers.keys)
        system.watchers.remove(left)
        assertTrue(system.observers.isEmpty())
    }
}
