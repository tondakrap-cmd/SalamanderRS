package cz.k4.salamander

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.text.TextUtils
import android.text.format.DateFormat
import android.text.format.Formatter
import android.util.TypedValue
import android.view.Gravity
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.ViewConfiguration
import android.view.ViewGroup
import android.widget.BaseAdapter
import android.widget.Button
import android.widget.FrameLayout
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ListView
import android.widget.TextView
import java.io.File
import java.text.Collator
import java.util.Date
import kotlin.concurrent.thread
import kotlin.math.abs

enum class SortBy(val label: String) { NAME("Jméno"), EXTENSION("Přípona"), SIZE("Velikost"), DATE("Datum") }

/** What the panels share. */
data class Settings(
    var sort: SortBy = SortBy.NAME,
    var descending: Boolean = false,
    var hidden: Boolean = false,
)

private fun arranged(entries: List<Entry>, settings: Settings): List<Entry> {
    val collator = Collator.getInstance()
    val byName = Comparator<Entry> { a, b -> collator.compare(a.name, b.name) }.thenBy { it.name }
    var order = when (settings.sort) {
        SortBy.NAME -> byName
        SortBy.EXTENSION -> compareBy<Entry> { it.extension }.then(byName)
        SortBy.SIZE -> compareBy<Entry> { it.size }.then(byName)
        SortBy.DATE -> compareBy<Entry> { it.modified ?: Long.MIN_VALUE }.then(byName)
    }
    if (settings.descending) order = order.reversed()
    return entries.sortedWith(compareBy<Entry> { !it.isDirectory }.then(order))
}

/** One of the two panels: path, list of files and a status line. */
@SuppressLint("ViewConstructor")
class PanelView(context: Context, private val settings: Settings, private val host: Host) : LinearLayout(context) {
    interface Host {
        fun onActivated(panel: PanelView)
        fun onOpen(panel: PanelView, entry: Entry)
        fun onPathClicked(panel: PanelView)
        fun onChanged(panel: PanelView)
        fun onCursorMoved(panel: PanelView)

        /** The right button of the mouse; the row under it has the cursor. */
        fun onContextMenu(panel: PanelView, x: Float, y: Float)

        /** The mouse began to drag what [selection] returns. */
        fun onDrag(panel: PanelView)
    }

    var path = "/"
        private set
    val marked = LinkedHashSet<String>()
    private var listing = Listing("", "", null, emptyList())
    private var entries: List<Entry> = emptyList()
    private var generation = 0

    /** Directory being opened; null when nothing is awaited. */
    private var wanted: String? = null

    /** The awaited directory is only read again, the user need not know. */
    private var quiet = false

    /** The files may have changed after the awaited reading began. */
    private var outdated = false

    /** False until the first directory is shown. */
    private var loaded = false

    /** The shown directory or, at start, the one being opened. */
    val lasting get() = if (loaded) path else wanted ?: path

    val isOpening get() = wanted != null && !quiet

    val inArchive get() = listing.inArchive

    val history = History()

    /**
     * Row for the keyboard and the mouse. Fingers do not need it, so it is visible only after one
     * of them was used, and only then it counts as selected.
     */
    private var cursor = 0
    var hasCursor = false
        private set

    /** Where a range marked with Shift and the mouse begins. */
    private var anchor = 0

    /** The beginning of a name being typed. */
    var typed = ""
        private set

    val current: Entry? get() = if (hasCursor) entryAt(cursor) else null

    /** Files shown, without directories. */
    val files get() = entries.filter { !it.isDirectory }

    private val pathView = TextView(context)
    private val list = ListView(context)
    private val message = TextView(context)
    private val status = TextView(context)
    private val waiting = WaitingRow(context, "Čekám na odpověď úložiště")
    private val waitingCard = LinearLayout(context)
    private val notice = Runnable { showWaiting() }
    private val dateFormat = DateFormat.getDateFormat(context)
    private val timeFormat = DateFormat.getTimeFormat(context)

    private val mouse = Mouse()
    private var isActive = false

    init {
        orientation = VERTICAL
        setBackgroundColor(context.getColor(R.color.background))
        pathView.apply {
            setPadding(dp(12), dp(10), dp(12), dp(10))
            setTextColor(context.getColor(R.color.text))
            setTypeface(typeface, Typeface.BOLD)
            isSingleLine = true
            ellipsize = TextUtils.TruncateAt.START
            setOnClickListener {
                host.onActivated(this@PanelView)
                host.onPathClicked(this@PanelView)
            }
        }
        addView(pathView, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
        message.apply {
            setPadding(dp(16), dp(24), dp(16), dp(24))
            gravity = Gravity.CENTER_HORIZONTAL
            setTextColor(context.getColor(R.color.secondary))
            visibility = GONE
        }
        addView(message, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
        list.adapter = Adapter()
        list.isFastScrollEnabled = true
        list.setOnTouchListener(mouse)
        list.setOnItemClickListener { _, _, position, _ ->
            host.onActivated(this)
            if (mouse.used) return@setOnItemClickListener clicked(position)
            hideCursor()
            val entry = entryAt(position)
            when {
                entry == null -> goUp()
                marked.isNotEmpty() -> toggle(entry)
                else -> host.onOpen(this, entry)
            }
        }
        list.setOnItemLongClickListener { _, _, position, _ ->
            // Holding the button of the mouse precedes dragging.
            if (mouse.used) return@setOnItemLongClickListener true
            host.onActivated(this)
            entryAt(position)?.let { toggle(it) }
            true
        }
        waitingCard.apply {
            orientation = VERTICAL
            setPadding(dp(20), dp(20), dp(12), dp(8))
            background = GradientDrawable().apply {
                setColor(context.getColor(R.color.bar))
                cornerRadius = dp(12).toFloat()
            }
            elevation = dp(6).toFloat()
            // Taps must not reach the list below.
            isClickable = true
            visibility = GONE
            addView(waiting)
            addView(Button(context, null, android.R.attr.borderlessButtonStyle).apply {
                text = "Zrušit"
                isAllCaps = false
                setTextColor(context.getColor(R.color.accent))
                setOnClickListener { cancelOpening() }
            }, LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT).apply { gravity = Gravity.END })
        }
        val files = FrameLayout(context).apply {
            addView(list, FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT))
            addView(waitingCard, FrameLayout.LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT, Gravity.CENTER).apply {
                marginStart = dp(24)
                marginEnd = dp(24)
            })
        }
        addView(files, LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f))
        status.apply {
            setPadding(dp(12), dp(6), dp(12), dp(6))
            setTextColor(context.getColor(R.color.secondary))
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 12f)
            isSingleLine = true
            ellipsize = TextUtils.TruncateAt.END
        }
        addView(status, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
        setActive(false)
    }

    private inner class Mouse : OnTouchListener {
        /** Whether the last touch came from a mouse, and the keys held during it. */
        var used = false
            private set
        var ctrl = false
            private set
        var shift = false
            private set
        private var x = 0f
        private var y = 0f
        private var dragged = true

        @SuppressLint("ClickableViewAccessibility") // The clicks themselves are left to the list.
        override fun onTouch(view: View, event: MotionEvent): Boolean {
            when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    used = event.isFromSource(InputDevice.SOURCE_MOUSE)
                    ctrl = event.metaState and KeyEvent.META_CTRL_ON != 0
                    shift = event.metaState and KeyEvent.META_SHIFT_ON != 0
                    x = event.x
                    y = event.y
                    dragged = false
                    if (used && event.buttonState and MotionEvent.BUTTON_SECONDARY != 0) {
                        dragged = true
                        host.onActivated(this@PanelView)
                        val position = list.pointToPosition(x.toInt(), y.toInt())
                        if (position >= 0) moveTo(position)
                        host.onContextMenu(this@PanelView, x, y + list.top)
                        return true
                    }
                }
                MotionEvent.ACTION_MOVE -> if (used && !dragged) {
                    val slop = ViewConfiguration.get(context).scaledTouchSlop
                    if (abs(event.x - x) > slop || abs(event.y - y) > slop) {
                        dragged = true
                        val position = list.pointToPosition(x.toInt(), y.toInt())
                        val entry = entryAt(position).takeIf { position >= 0 } ?: return false
                        host.onActivated(this@PanelView)
                        moveTo(position)
                        // Dragging a file that is not marked means only that one.
                        if (entry.path !in marked) clearMarks()
                        host.onDrag(this@PanelView)
                    }
                }
            }
            return false
        }
    }

    private fun clicked(position: Int) {
        val entry = entryAt(position)
        val from = anchor
        val again = hasCursor && cursor == position
        moveTo(position)
        when {
            mouse.shift -> {
                anchor = from
                val range = minOf(from, position)..maxOf(from, position)
                mark(range.mapNotNull { entryAt(it)?.path }, true)
            }
            mouse.ctrl -> entry?.let { toggle(it) }
            !again -> {}
            entry == null -> goUp()
            else -> host.onOpen(this, entry)
        }
    }

    private fun hideCursor() {
        typed = ""
        if (!hasCursor) return
        hasCursor = false
        show()
    }

    private val rows get() = (list.adapter as Adapter).count

    /** Moves the cursor to a row and shows it. */
    fun moveTo(row: Int) {
        if (rows == 0) return
        val old = cursor
        cursor = row.coerceIn(0, rows - 1)
        anchor = cursor
        val shown = hasCursor
        hasCursor = true
        show()
        val visible = list.firstVisiblePosition..list.lastVisiblePosition
        if (cursor <= visible.first) {
            list.setSelection(cursor)
        } else if (cursor >= visible.last) {
            list.setSelection(maxOf(0, cursor - maxOf(0, visible.last - visible.first - 1)))
        }
        if (old != cursor || !shown) host.onCursorMoved(this)
    }

    /** The first use only shows the cursor on a row that is visible. */
    fun moveBy(rows: Int) {
        if (hasCursor) return moveTo(cursor + rows)
        moveTo(if (cursor in list.firstVisiblePosition..list.lastVisiblePosition) cursor else list.firstVisiblePosition)
    }

    val pageRows get() = maxOf(1, list.lastVisiblePosition - list.firstVisiblePosition - 1)

    fun showCursor() = moveBy(0)

    /** Marks the row under the cursor, or takes the mark away, and goes on. */
    fun markAndMove(delta: Int) {
        if (!hasCursor) return showCursor()
        current?.let { toggle(it) }
        moveTo(cursor + delta)
    }

    /** Finds a name by its beginning, which may contain `*` and `?`. Returns false when there is none. */
    fun type(text: String): Boolean {
        if (text.isNotEmpty() && !find(text, if (hasCursor) cursor else 0, 1)) return false
        typed = text
        show()
        return true
    }

    fun nextTyped(delta: Int) {
        find(typed, cursor + delta, delta)
    }

    private fun find(text: String, from: Int, delta: Int): Boolean {
        val names = entries.map { it.name }
        val matches = if ('*' in text || '?' in text) {
            Core.matching("$text*", names.toTypedArray()).map { it == '1' }
        } else {
            names.map { it.startsWith(text, ignoreCase = true) }
        }
        val first = if (hasParent) 1 else 0
        val found = (0 until rows).map { Math.floorMod(from + it * delta, rows) }.firstOrNull { matches.getOrElse(it - first) { false } }
        if (found != null) moveTo(found)
        return found != null
    }

    private fun dp(value: Int) = (value * resources.displayMetrics.density).toInt()

    /** The first row leads to the parent directory. */
    private val hasParent get() = parentOf(path) != null

    private fun entryAt(position: Int): Entry? = entries.getOrNull(if (hasParent) position - 1 else position)

    fun setActive(active: Boolean) {
        val color = context.getColor(if (active) R.color.active else R.color.bar)
        pathView.setBackgroundColor(color)
        status.setBackgroundColor(color)
        if (isActive == active) return
        isActive = active
        if (hasCursor) (list.adapter as Adapter).notifyDataSetChanged()
    }

    fun goUp(): Boolean {
        val parent = parentOf(path) ?: return false
        open(parent, nameOf(path))
        return true
    }

    /**
     * Shows directory `target`; when it cannot be read, the panel stays where it is. The
     * list is scrolled to the entry `select`.
     */
    fun open(target: String, select: String? = null) = read(target, select, false) { target }

    /** Shows the nearest existing directory above `target`, or `fallback` when none is left. */
    fun start(target: String, fallback: String) = read(target, null, false) {
        var path = target
        while (!isRemote(path) && path != "/" && !File(path).exists()) path = parentOf(path) ?: "/"
        if (path == "/") fallback else path
    }

    /** Reads the directory again; what is just being opened is not disturbed. */
    fun refresh(quiet: Boolean = true) {
        if (wanted != null) outdated = true else read(path, null, quiet) { path }
    }

    /** `resolve` runs in the thread, too: a slow disk must not stop the application. */
    private fun read(target: String, select: String?, quiet: Boolean, resolve: () -> String) {
        val run = ++generation
        wanted = target
        outdated = false
        this.quiet = quiet
        if (!loaded) pathView.text = target
        waitingCard.visibility = GONE
        removeCallbacks(notice)
        postDelayed(notice, NOTICE_DELAY)
        val used = settings.copy()
        thread(name = "panel") {
            var found = target
            var sorted = emptyList<Entry>()
            val result = try {
                found = resolve()
                Listing.read(found, used.hidden).also { sorted = arranged(it.entries, used) }
            } catch (error: RuntimeException) {
                Listing(error.message ?: "chyba", "", null, emptyList())
            }
            post { if (run == generation) arrived(found, select, result, sorted, used) }
        }
    }

    private fun arrived(target: String, select: String?, result: Listing, sorted: List<Entry>, used: Settings) {
        stopWaiting()
        if (result.error.isNotEmpty() && target != path && loaded) {
            android.widget.Toast.makeText(context, "$target: ${result.error}", android.widget.Toast.LENGTH_LONG).show()
            // Opening may have replaced a refresh that was still running.
            refresh()
            return
        }
        val moved = target != path
        val under = entryAt(cursor)?.name
        if (moved) {
            marked.clear()
            typed = ""
        }
        path = target
        loaded = true
        if (result.error.isEmpty()) history.add(target)
        listing = result
        entries = sorted
        marked.retainAll(result.entries.mapTo(HashSet()) { it.path })
        val first = if (hasParent) 1 else 0
        val at = select?.let { name -> entries.indexOfFirst { it.name == name } } ?: -1
        // Reading again keeps the cursor on its file, or at least in its place.
        val stays = if (moved || at >= 0) -1 else entries.indexOfFirst { it.name == under }
        cursor = when {
            at >= 0 -> at + first
            moved -> 0
            stays >= 0 -> stays + first
            else -> cursor
        }.coerceIn(0, maxOf(0, entries.size + first - 1))
        anchor = cursor
        show()
        if (at >= 0) {
            list.setSelection(maxOf(0, at - 2))
        } else if (moved) {
            list.setSelection(0)
        }
        host.onChanged(this)
        if (hasCursor) host.onCursorMoved(this)
        if (outdated || used.hidden != settings.hidden) refresh() else if (used != settings) sort()
    }

    private fun showWaiting() {
        val target = wanted ?: return
        if (quiet) {
            status.text = "Načítám znovu…"
            return
        }
        waiting.text = "Otevírám ${placeName(target)}…"
        waitingCard.visibility = VISIBLE
    }

    private fun stopWaiting() {
        generation++
        wanted = null
        removeCallbacks(notice)
        waitingCard.visibility = GONE
    }

    /** Stays in the shown directory. Returns false when the user is not waiting for any. */
    fun cancelOpening(): Boolean {
        val target = wanted
        if (target == null || quiet) return false
        stopWaiting()
        if (!loaded) {
            path = target
            loaded = true
            listing = Listing("Otevírání zrušeno. Jiné místo vyberete klepnutím na cestu.", "", null, emptyList())
            show()
            host.onChanged(this)
        } else {
            refresh()
        }
        return true
    }

    /** Sorts the shown list by the current settings. */
    fun sort() {
        val shown = listing
        val used = settings.copy()
        thread(name = "sort") {
            val sorted = arranged(shown.entries, used)
            post {
                if (listing !== shown || used != settings) return@post
                val under = entryAt(cursor)
                entries = sorted
                if (under != null) cursor = entries.indexOf(under) + if (hasParent) 1 else 0
                show()
            }
        }
    }

    private fun toggle(entry: Entry) {
        if (!marked.remove(entry.path)) marked.add(entry.path)
        show()
        host.onChanged(this)
    }

    fun markAll() {
        entries.mapTo(marked) { it.path }
        show()
        host.onChanged(this)
    }

    /** Marks what is in `paths`, or takes the marks away. */
    fun mark(paths: Collection<String>, on: Boolean) {
        val shown = entries.mapTo(HashSet()) { it.path }
        if (on) paths.filterTo(marked) { it in shown } else marked.removeAll(paths.toSet())
        show()
        host.onChanged(this)
    }

    /** Marks files by their names, see `Mask` in src/model.rs. */
    fun markMatching(mask: String, on: Boolean) {
        val files = files
        val matches = Core.matching(mask, files.map { it.name }.toTypedArray())
        mark(files.filterIndexed { index, _ -> matches[index] == '1' }.map { it.path }, on)
    }

    /** One step in the history; false when there is none. */
    fun step(delta: Int): Boolean {
        val target = history.step(delta) ?: return false
        open(target)
        return true
    }

    fun invertMarks() {
        val inverted = entries.map { it.path }.filter { it !in marked }
        marked.clear()
        marked.addAll(inverted)
        show()
        host.onChanged(this)
    }

    fun clearMarks() {
        marked.clear()
        show()
        host.onChanged(this)
    }

    /** Marked entries in the order of the list; without them the one under the cursor. */
    fun selection(): List<Entry> = if (marked.isEmpty()) listOfNotNull(current) else entries.filter { it.path in marked }

    private fun show() {
        pathView.text = path
        (list.adapter as Adapter).notifyDataSetChanged()
        message.text = listing.error.ifEmpty { "Složka je prázdná" }
        message.visibility = if (entries.isEmpty()) VISIBLE else GONE
        val parts = mutableListOf<String>()
        if (marked.isEmpty()) {
            val directories = entries.count { it.isDirectory }
            parts.add("Složek: $directories, souborů: ${entries.size - directories}")
        } else {
            val size = selection().filter { !it.isDirectory }.sumOf { it.size }
            parts.add("Označeno ${marked.size} z ${entries.size} (${Formatter.formatShortFileSize(context, size)})")
        }
        listing.free?.let { parts.add("Volno ${Formatter.formatShortFileSize(context, it)}") }
        if (listing.note.isNotEmpty()) parts.add(listing.note)
        status.text = if (typed.isEmpty()) parts.joinToString("  ·  ") else "Hledání: $typed"
    }

    private class Row(val icon: ImageView, val name: TextView, val detail: TextView)

    private inner class Adapter : BaseAdapter() {
        override fun getCount() = entries.size + if (hasParent) 1 else 0
        override fun getItem(position: Int) = entryAt(position)
        override fun getItemId(position: Int) = position.toLong()

        override fun getView(position: Int, recycled: View?, parent: ViewGroup): View {
            val view = recycled ?: createRow()
            val row = view.tag as Row
            val entry = entryAt(position)
            view.setBackgroundColor(
                if (!hasCursor || position != cursor) Color.TRANSPARENT else context.getColor(if (isActive) R.color.active else R.color.bar),
            )
            if (entry == null) {
                row.icon.setImageResource(R.drawable.ic_up)
                row.icon.contentDescription = "Nadřazená složka"
                row.icon.isClickable = false
                row.name.text = ".."
                row.name.setTextColor(context.getColor(R.color.text))
                row.detail.text = "Nadřazená složka"
                return view
            }
            val isMarked = entry.path in marked
            row.icon.setImageResource(
                when {
                    isMarked -> R.drawable.ic_marked
                    entry.isDirectory -> R.drawable.ic_folder
                    entry.isArchive -> R.drawable.ic_archive
                    else -> R.drawable.ic_file
                },
            )
            row.icon.contentDescription = if (isMarked) "Zrušit označení ${entry.name}" else "Označit ${entry.name}"
            row.icon.setOnClickListener {
                host.onActivated(this@PanelView)
                hideCursor()
                toggle(entry)
            }
            row.name.text = entry.name
            row.name.setTextColor(context.getColor(if (isMarked) R.color.marked else R.color.text))
            val parts = mutableListOf<String>()
            if (!entry.isDirectory) parts.add(Formatter.formatShortFileSize(context, entry.size))
            entry.modified?.let {
                val date = Date(it * 1000)
                parts.add("${dateFormat.format(date)} ${timeFormat.format(date)}")
            }
            if (entry.link.isNotEmpty()) parts.add("→ ${entry.link}")
            row.detail.text = parts.joinToString("   ")
            return view
        }

        private fun createRow(): View {
            val icon = ImageView(context).apply {
                setPadding(dp(12), dp(12), dp(12), dp(12))
                scaleType = ImageView.ScaleType.FIT_CENTER
                isFocusable = false
            }
            val name = TextView(context).apply {
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 16f)
                isSingleLine = true
                ellipsize = TextUtils.TruncateAt.MIDDLE
            }
            val detail = TextView(context).apply {
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 12f)
                setTextColor(context.getColor(R.color.secondary))
                isSingleLine = true
                ellipsize = TextUtils.TruncateAt.END
            }
            val texts = LinearLayout(context).apply {
                orientation = VERTICAL
                gravity = Gravity.CENTER_VERTICAL
                addView(name)
                addView(detail)
            }
            return LinearLayout(context).apply {
                orientation = HORIZONTAL
                minimumHeight = dp(56)
                setPadding(0, 0, dp(12), 0)
                addView(icon, LayoutParams(dp(56), dp(56)))
                addView(texts, LayoutParams(0, LayoutParams.MATCH_PARENT, 1f))
                tag = Row(icon, name, detail)
            }
        }
    }
}
