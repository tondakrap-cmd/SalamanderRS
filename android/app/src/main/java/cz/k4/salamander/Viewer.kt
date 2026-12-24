package cz.k4.salamander

import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.graphics.Paint
import android.graphics.Typeface
import android.text.format.Formatter
import android.util.TypedValue
import android.view.KeyEvent
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.EditorInfo
import android.widget.BaseAdapter
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ListView
import android.widget.PopupMenu
import android.widget.TextView
import android.widget.Toast

/** The beginning of a file as text or as numbers; reading is in src/textfile.rs. */
class FileText(
    val error: String,
    /** Name of the encoding, or [HEX]. */
    val form: String,
    val size: Long,
    val shown: Long,
    val lines: List<String>,
) {
    val isHex get() = form == HEX

    companion object {
        const val HEX = "hex"

        /** An empty form recognizes it; `end` reads the end instead. Not for the UI thread. */
        fun read(path: String, form: String, end: Boolean = false): FileText {
            val fields = Core.view(path, form, end).split('\u0000')
            return FileText(fields[0], fields[1], fields[2].toLongOrNull() ?: 0, fields[3].toLongOrNull() ?: 0, linesOf(fields[4]))
        }

        private const val LONGEST = 4000

        /** Very long lines are divided, one of them would stop the list. */
        fun linesOf(text: String): List<String> = text.removeSuffix("\n").split('\n').flatMap { line ->
            line.trimEnd('\r').let { if (it.length <= LONGEST) listOf(it) else it.chunked(LONGEST) }
        }

        /** The next line with `wanted` from `from` on, or -1. */
        fun find(lines: List<String>, wanted: String, from: Int, forward: Boolean): Int {
            val order = if (forward) maxOf(from, 0) until lines.size else minOf(from, lines.size - 1) downTo 0
            return order.firstOrNull { lines[it].contains(wanted, ignoreCase = true) } ?: -1
        }
    }
}

/** Shows the lines of a file; a long press copies one. */
class TextLines(context: Context) : ListView(context) {
    private var shown: List<String> = emptyList()
    private var size = 12f

    /** Emphasized line, -1 for none. */
    var current = -1
        private set

    init {
        divider = null
        isFastScrollEnabled = true
        adapter = Lines()
        setOnItemLongClickListener { _, _, position, _ ->
            context.getSystemService(ClipboardManager::class.java)?.setPrimaryClip(ClipData.newPlainText(null, shown[position]))
            Toast.makeText(context, "Řádek je zkopírovaný.", Toast.LENGTH_SHORT).show()
            true
        }
    }

    fun show(text: FileText) {
        shown = text.lines
        current = -1
        val metrics = resources.displayMetrics
        size = 12f
        if (text.isHex) {
            // The columns make sense only when a whole line fits.
            val paint = Paint().apply {
                typeface = Typeface.MONOSPACE
                textSize = TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_SP, size, metrics)
            }
            val needed = paint.measureText(shown.firstOrNull().orEmpty()) + 20 * metrics.density
            val available = if (width > 0) width else metrics.widthPixels
            size *= minOf(1f, available / needed)
        }
        (adapter as Lines).notifyDataSetChanged()
    }

    fun goTo(line: Int) {
        current = line
        (adapter as Lines).notifyDataSetChanged()
        setSelection(maxOf(0, line - 3))
    }

    private inner class Lines : BaseAdapter() {
        override fun getCount() = shown.size
        override fun getItem(position: Int) = shown[position]
        override fun getItemId(position: Int) = position.toLong()

        override fun getView(position: Int, recycled: View?, parent: ViewGroup): View {
            val pad = (8 * resources.displayMetrics.density).toInt()
            val view = recycled as TextView? ?: TextView(context).apply {
                typeface = Typeface.MONOSPACE
                setPadding(pad, 0, pad, 0)
                setTextColor(context.getColor(R.color.text))
            }
            view.setTextSize(TypedValue.COMPLEX_UNIT_SP, size)
            view.text = shown[position]
            view.setBackgroundColor(context.getColor(if (position == current) R.color.active else R.color.background))
            return view
        }
    }
}

/** The viewer: text in several encodings or numbers, with searching. */
class Viewer(activity: Activity, private val waiting: Waiting, private val path: String, title: String, private val end: Boolean) :
    FullScreen(activity, title) {
    private val lines = TextLines(activity)
    private var text: FileText? = null
    private val wanted = EditText(activity).apply {
        hint = "Hledat"
        isSingleLine = true
        imeOptions = EditorInfo.IME_ACTION_SEARCH
        setOnEditorActionListener { _, _, _ ->
            find(true)
            true
        }
    }
    private val search = LinearLayout(activity).apply {
        visibility = View.GONE
        addView(wanted, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
    }

    init {
        button("Hledat") { openSearch() }
        button("Zobrazit jako") { chooseForm(it) }
        button("Zavřít") { dismiss() }
        for ((label, forward) in listOf("▲" to false, "▼" to true)) {
            search.addView(android.widget.Button(activity, null, android.R.attr.borderlessButtonStyle).apply {
                this.text = label
                contentDescription = if (forward) "Další výskyt" else "Předchozí výskyt"
                setOnClickListener { find(forward) }
            }, LinearLayout.LayoutParams(dp(48), dp(48)))
        }
        body.addView(search)
        body.addView(lines, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, 0, 1f))
    }

    /** Reads the file first, so that an error does not open an empty window. */
    fun open(form: String = "") = waiting.run("Otevírám ${nameOf(path)}…", true, { FileText.read(path, form, end) }) { read ->
        if (read.error.isNotEmpty()) {
            Toast.makeText(activity, "${nameOf(path)}: ${read.error}", Toast.LENGTH_LONG).show()
            return@run
        }
        text = read
        lines.show(read)
        if (end) lines.setSelection(read.lines.size - 1)
        val size = Formatter.formatFileSize(activity, read.size)
        val part = if (read.shown < read.size) ", zobrazen jen ${if (end) "konec" else "začátek"} (${Formatter.formatFileSize(activity, read.shown)})" else ""
        status.text = "${if (read.isHex) "Hexadecimálně" else read.form}, $size$part"
        show()
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (event.action != KeyEvent.ACTION_DOWN) return super.dispatchKeyEvent(event)
        when {
            event.keyCode == KeyEvent.KEYCODE_F7 || event.isCtrlPressed && event.keyCode == KeyEvent.KEYCODE_F -> openSearch()
            event.keyCode == KeyEvent.KEYCODE_F3 -> find(!event.isShiftPressed)
            event.keyCode == KeyEvent.KEYCODE_H && !wanted.isFocused -> open(if (text?.isHex == true) "" else FileText.HEX)
            else -> return super.dispatchKeyEvent(event)
        }
        return true
    }

    fun openSearch() {
        search.visibility = View.VISIBLE
        wanted.requestFocus()
    }

    fun find(forward: Boolean) {
        val all = text?.lines ?: return
        val searched = wanted.text.toString()
        if (searched.isEmpty()) return openSearch()
        val from = if (lines.current < 0) lines.firstVisiblePosition else lines.current + if (forward) 1 else -1
        val found = FileText.find(all, searched, from, forward)
        if (found < 0) Toast.makeText(activity, "Nenalezeno", Toast.LENGTH_SHORT).show() else lines.goTo(found)
    }

    private fun chooseForm(anchor: View) {
        val forms = listOf("UTF-8", "Windows-1250", "ISO 8859-2", "UTF-16 LE", "UTF-16 BE", FileText.HEX)
        val popup = PopupMenu(activity, anchor)
        forms.forEachIndexed { index, form ->
            popup.menu.add(0, index, index, if (form == FileText.HEX) "Hexadecimálně" else "Text $form").apply {
                isCheckable = true
                isChecked = form == text?.form
            }
        }
        popup.setOnMenuItemClickListener {
            open(forms[it.itemId])
            true
        }
        popup.show()
    }
}
