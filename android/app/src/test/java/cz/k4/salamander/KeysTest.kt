package cz.k4.salamander

import android.view.KeyEvent
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class KeysTest {
    private fun command(code: Int, vararg held: String) = commandOf(code, "ctrl" in held, "shift" in held, "alt" in held)

    @Test
    fun keysWorkAsOnTheDesktop() {
        assertEquals(Command.COPY, command(KeyEvent.KEYCODE_F5))
        assertEquals(Command.PACK, command(KeyEvent.KEYCODE_F5, "alt"))
        assertEquals(Command.SORT_DATE, command(KeyEvent.KEYCODE_F5, "ctrl"))
        assertEquals(Command.DELETE, command(KeyEvent.KEYCODE_FORWARD_DEL))
        assertEquals(Command.CLIP_COPY, command(KeyEvent.KEYCODE_C, "ctrl"))
        assertEquals(Command.COPY_PATH, command(KeyEvent.KEYCODE_C, "ctrl", "shift"))
    }

    @Test
    fun otherCombinationsDoNothing() {
        // Deleting must not be reached by a slip of another shortcut.
        assertNull(command(KeyEvent.KEYCODE_FORWARD_DEL, "ctrl"))
        assertNull(command(KeyEvent.KEYCODE_F8, "ctrl", "shift"))
        assertNull(command(KeyEvent.KEYCODE_C))
        assertNull(command(KeyEvent.KEYCODE_BACK))
    }

    @Test
    fun receivedNamesStayInTheDirectory() {
        assertEquals(".._x", Received.safeName("../x", 0))
        assertEquals("soubor 2", Received.safeName("..", 1))
        assertEquals("soubor 1", Received.safeName(null, 0))
        assertEquals("fotka 1.jpg", Received.safeName("fotka 1.jpg\n", 0))
    }

    @Test
    fun ownProviderIsRecognized() {
        assertTrue(Received.isOwn("cz.k4.salamander.files", "cz.k4.salamander"))
        assertTrue(Received.isOwn("0@cz.k4.salamander.files", "cz.k4.salamander"))
        assertTrue(Received.isOwn("10@0@cz.k4.salamander.files", "cz.k4.salamander"))
        assertFalse(Received.isOwn("com.android.providers.media.documents", "cz.k4.salamander"))
        assertFalse(Received.isOwn(null, "cz.k4.salamander"))
    }
}
