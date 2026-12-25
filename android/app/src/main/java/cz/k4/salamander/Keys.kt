package cz.k4.salamander

import android.view.KeyCharacterMap
import android.view.KeyEvent

/** What a key of a hardware keyboard does in the panels; the same keys as on the desktop. */
enum class Command {
    SWITCH_PANEL, SWAP_PANELS, UP, OPEN, OPEN_WITH, IN_LEFT, IN_RIGHT, BACK, FORWARD, HOME, PLACES_LEFT, PLACES_RIGHT, PATH,
    CURSOR_UP, CURSOR_DOWN, PAGE_UP, PAGE_DOWN, FIRST, LAST, MARK, MARK_UP, MARK_DOWN, MARK_ALL, CLEAR_MARKS, INVERT,
    MARK_GROUP, UNMARK_GROUP, COMPARE, RENAME, VIEW, EDIT, NEW_FILE, COPY, MOVE, NEW_FOLDER, DELETE, DELETE_FOR_GOOD,
    PROPERTIES, ATTRIBUTES, CLIP_COPY, CLIP_CUT, CLIP_PASTE, COPY_PATH, PACK, UNPACK, FIND, HIDDEN, REFRESH, SORT_NAME,
    SORT_EXTENSION, SORT_DATE, SORT_SIZE, PREVIEW, SIZE_MAP, SHARE, NEW_WINDOW, SERVERS, ACCOUNTS, MENU, HELP, EXIT, NOTHING,
}

private val DIGITS = KeyEvent.KEYCODE_0..KeyEvent.KEYCODE_9

/**
 * The number of the hot folder with Ctrl and a digit, or null. The codes belong to the row of keys,
 * so it works on a Czech keyboard as well, where the row writes accented letters.
 */
fun hotFolderOf(event: KeyEvent): Int? =
    if (event.isCtrlPressed && !event.isAltPressed && event.keyCode in DIGITS) event.keyCode - KeyEvent.KEYCODE_0 else null

/** The character for the quick search, or null. */
fun typedCharacter(event: KeyEvent): Char? {
    // Right Alt writes characters, too.
    if (event.isCtrlPressed || event.isMetaPressed) return null
    val typed = event.unicodeChar
    val isAccent = typed and KeyCharacterMap.COMBINING_ACCENT != 0
    return if (isAccent || typed < ' '.code || typed > Char.MAX_VALUE.code) null else typed.toChar()
}

fun commandOf(code: Int, ctrl: Boolean, shift: Boolean, alt: Boolean): Command? {
    val plain = !ctrl && !shift && !alt
    val onlyCtrl = ctrl && !shift && !alt
    val onlyShift = shift && !ctrl && !alt
    val onlyAlt = alt && !ctrl && !shift
    return when (code) {
        KeyEvent.KEYCODE_TAB -> Command.SWITCH_PANEL
        KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER, KeyEvent.KEYCODE_DPAD_CENTER -> when {
            alt -> Command.PROPERTIES
            shift -> Command.OPEN_WITH
            else -> Command.OPEN
        }
        KeyEvent.KEYCODE_DEL -> Command.UP.takeIf { plain }
        KeyEvent.KEYCODE_ESCAPE -> Command.NOTHING
        KeyEvent.KEYCODE_INSERT, KeyEvent.KEYCODE_SPACE -> Command.MARK.takeIf { plain }
        KeyEvent.KEYCODE_FORWARD_DEL -> if (onlyShift) Command.DELETE_FOR_GOOD else Command.DELETE.takeIf { plain }
        KeyEvent.KEYCODE_DPAD_UP -> if (onlyShift) Command.MARK_UP else Command.CURSOR_UP.takeIf { plain }
        KeyEvent.KEYCODE_DPAD_DOWN -> if (onlyShift) Command.MARK_DOWN else Command.CURSOR_DOWN.takeIf { plain }
        KeyEvent.KEYCODE_DPAD_LEFT -> if (onlyAlt) Command.BACK else Command.IN_LEFT.takeIf { onlyCtrl }
        KeyEvent.KEYCODE_DPAD_RIGHT -> if (onlyAlt) Command.FORWARD else Command.IN_RIGHT.takeIf { onlyCtrl }
        KeyEvent.KEYCODE_PAGE_UP -> if (onlyCtrl) Command.UP else Command.PAGE_UP.takeIf { plain }
        KeyEvent.KEYCODE_PAGE_DOWN -> if (onlyCtrl) Command.OPEN else Command.PAGE_DOWN.takeIf { plain }
        KeyEvent.KEYCODE_MOVE_HOME -> if (onlyAlt) Command.HOME else Command.FIRST.takeIf { plain }
        KeyEvent.KEYCODE_MOVE_END -> Command.LAST.takeIf { plain }
        KeyEvent.KEYCODE_NUMPAD_ADD -> Command.MARK_GROUP
        KeyEvent.KEYCODE_NUMPAD_SUBTRACT -> Command.UNMARK_GROUP
        KeyEvent.KEYCODE_NUMPAD_MULTIPLY -> Command.INVERT
        KeyEvent.KEYCODE_EQUALS, KeyEvent.KEYCODE_PLUS -> Command.MARK_GROUP.takeIf { ctrl && !alt }
        KeyEvent.KEYCODE_MINUS -> Command.UNMARK_GROUP.takeIf { ctrl && !alt }
        KeyEvent.KEYCODE_F1 -> if (onlyAlt) Command.PLACES_LEFT else Command.HELP.takeIf { plain }
        KeyEvent.KEYCODE_F2 -> when {
            onlyAlt -> Command.PLACES_RIGHT
            onlyShift -> Command.COMPARE
            onlyCtrl -> Command.ATTRIBUTES
            else -> Command.RENAME.takeIf { plain }
        }
        KeyEvent.KEYCODE_F3 -> if (onlyCtrl) Command.SORT_NAME else Command.VIEW.takeIf { plain }
        KeyEvent.KEYCODE_F4 -> when {
            onlyCtrl -> Command.SORT_EXTENSION
            onlyShift -> Command.NEW_FILE
            else -> Command.EDIT.takeIf { plain }
        }
        KeyEvent.KEYCODE_F5 -> when {
            onlyCtrl -> Command.SORT_DATE
            onlyAlt -> Command.PACK
            else -> Command.COPY.takeIf { plain }
        }
        KeyEvent.KEYCODE_F6 -> if (onlyCtrl) Command.SORT_SIZE else Command.MOVE.takeIf { plain }
        KeyEvent.KEYCODE_F7 -> when {
            onlyAlt -> Command.FIND
            onlyShift -> Command.PATH
            else -> Command.NEW_FOLDER.takeIf { plain }
        }
        KeyEvent.KEYCODE_F8 -> if (onlyShift) Command.DELETE_FOR_GOOD else Command.DELETE.takeIf { plain }
        KeyEvent.KEYCODE_F9 -> if (onlyAlt) Command.UNPACK else Command.MENU.takeIf { plain }
        KeyEvent.KEYCODE_F10 -> Command.MENU.takeIf { plain }
        else -> when {
            ctrl && shift && !alt -> when (code) {
                KeyEvent.KEYCODE_C -> Command.COPY_PATH
                KeyEvent.KEYCODE_K -> Command.ACCOUNTS
                else -> null
            }
            onlyCtrl -> when (code) {
                KeyEvent.KEYCODE_A -> Command.MARK_ALL
                KeyEvent.KEYCODE_C -> Command.CLIP_COPY
                KeyEvent.KEYCODE_D -> Command.CLEAR_MARKS
                KeyEvent.KEYCODE_G -> Command.SIZE_MAP
                KeyEvent.KEYCODE_H -> Command.HIDDEN
                KeyEvent.KEYCODE_I -> Command.INVERT
                KeyEvent.KEYCODE_K -> Command.SERVERS
                KeyEvent.KEYCODE_L -> Command.PATH
                KeyEvent.KEYCODE_N -> Command.NEW_WINDOW
                KeyEvent.KEYCODE_P -> Command.PREVIEW
                KeyEvent.KEYCODE_Q -> Command.EXIT
                KeyEvent.KEYCODE_R -> Command.REFRESH
                KeyEvent.KEYCODE_S -> Command.SHARE
                KeyEvent.KEYCODE_U -> Command.SWAP_PANELS
                KeyEvent.KEYCODE_V -> Command.CLIP_PASTE
                KeyEvent.KEYCODE_X -> Command.CLIP_CUT
                else -> null
            }
            else -> null
        }
    }
}

const val SHORTCUTS = """Panely
Tab – druhý panel, Ctrl+U – prohodit panely
Enter – otevřít, Shift+Enter – vybrat aplikaci
Backspace – nadřazená složka
Alt+← a Alt+→ – historie, Alt+Home – úložiště
Alt+F1 a Alt+F2 – kam přejít v levém a pravém panelu
Ctrl+← a Ctrl+→ – otevřít složku v levém a pravém panelu
Ctrl+L – zadat cestu
Ctrl+1 až 0 – rychlá složka, s Shift uložit
Psaní písmen – hledání jména, ↑ a ↓ další shoda, Esc konec

Označování
Insert nebo mezerník – označit, Shift+↑ a ↓ – označovat
Num + a Num − – podle masky, Num * – obrátit
Ctrl+A – vše, Ctrl+D – nic, Shift+F2 – porovnat složky

Soubory
F2 přejmenovat, F3 zobrazit, F4 upravit, Shift+F4 nový soubor
F5 kopírovat, F6 přesunout, F7 nová složka
F8 nebo Delete – smazat, s Shift natrvalo
Ctrl+C, Ctrl+X, Ctrl+V – kopírovat, vyjmout, vložit
Ctrl+Shift+C – cesta jako text
Alt+Enter – vlastnosti, Ctrl+F2 – atributy
Alt+F5 zabalit, Alt+F9 rozbalit, Alt+F7 hledat
Ctrl+S – sdílet

Ostatní
Ctrl+H skryté soubory, Ctrl+R obnovit, Ctrl+P náhled
Ctrl+G mapa velikostí
Ctrl+F3 až F6 – řadit podle jména, přípony, data, velikosti
Ctrl+K servery, Ctrl+Shift+K cloudové účty
Ctrl+N nové okno, F9 nabídka, Ctrl+Q konec

Prohlížeč: F7 nebo Ctrl+F hledat, F3 a Shift+F3 další a předchozí, H hexadecimálně
Editor: Ctrl+S nebo F2 uložit

Myš
Klepnutí vybere, druhé otevře, pravé tlačítko ukáže nabídku
Ctrl+klepnutí označí, Shift+klepnutí označí rozsah
Soubory jdou přetáhnout do druhého panelu i mezi okny"""
