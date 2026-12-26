package cz.k4.salamander

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.icu.text.Collator
import android.icu.text.RuleBasedCollator
import android.os.SystemClock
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
import java.util.Date
import kotlin.concurrent.thread
import kotlin.math.abs

enum class SortBy(val label: String) { NAME("Jméno"), EXTENSION("Přípona"), SIZE("Velikost"), DATE("Datum") }

/** What a panel lists and how; only in the look for tablets each panel has its own order. */
data class Settings(
    var sort: SortBy = SortBy.NAME,
    var descending: Boolean = false,
    var hidden: Boolean = false,
)

private fun arranged(entries: List<Entry>, settings: Settings): List<Entry> {
    val collator = Collator.getInstance()
    // "file10" goes after "file2".
    (collator as? RuleBasedCollator)?.numericCollation = true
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
class PanelView(context: Context, val settings: Settings, private val host: Host) : LinearLayout(context) {
    interface Host {
        fun onActivated(panel: PanelView)
        fun onOpen(panel: PanelView, entry: Entry)
        fun onPathClicked(panel: PanelView)
        fun onChanged(panel: PanelView)
        fun onCursorMoved(panel: PanelView)

        /** The shown directory was read again and is different; `since` is when that reading began. */
        fun onFilesChanged(panel: PanelView, since: Long)

        /** The right button of the mouse; the row under it has the cursor. */
        fun onContextMenu(panel: PanelView, x: Float, y: Float)

        /** The mouse began to drag what [selection] returns. */
        fun onDrag(panel: PanelView)

        /** A tap on the heading of a column. */
        fun onSort(panel: PanelView, sort: SortBy)

        /** Something is just changing files; the panels are read again after it. */
        val isWorking: Boolean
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

    /** Whether the shown list was read with hidden files. */
    private var shownHidden = false

    /** The shown directory or, at start, the one being opened. */
    val lasting get() = if (loaded) path else wanted ?: path

    val isOpening get() = wanted != null && !quiet

    val inArchive get() = listing.inArchive

    val history = History()

    /** The dense list with columns for tablets, see [setLook]. */
    private var isTable = false
    private var look = Look()
    private var columns = emptyMap<Column, Int>()

    /**
     * Row for the keyboard and the mouse. Fingers do not need it, so it is visible only after one
     * of them was used, and only then it counts as selected. The table shows it always.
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

    /** Headings of the columns and the file under the cursor; only with the table. */
    private val header = LinearLayout(context)
    private val info = TextView(context)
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
        header.visibility = GONE
        addView(header, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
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
            val wasActive = isActive
            host.onActivated(this)
            if (mouse.used || isTable) return@setOnItemClickListener clicked(position, wasActive)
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
            if (isTable) moveTo(position, true)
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
        info.apply {
            setPadding(dp(8), dp(3), dp(8), dp(3))
            setTextColor(context.getColor(R.color.text))
            setBackgroundColor(context.getColor(R.color.bar))
            isSingleLine = true
            ellipsize = TextUtils.TruncateAt.MIDDLE
            visibility = GONE
        }
        addView(info, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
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

    private fun clicked(position: Int, wasActive: Boolean) {
        val entry = entryAt(position)
        val from = anchor
        // The table shows the cursor in both panels; the first tap only goes to the other one.
        val again = hasCursor && cursor == position && (wasActive || !isTable)
        moveTo(position, true)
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
        host.onCursorMoved(this)
    }

    private val rows get() = (list.adapter as Adapter).count

    /** Moves the cursor to a row and shows it. A list that was `touched` stays still under the finger. */
    fun moveTo(row: Int, touched: Boolean = false) {
        if (rows == 0) return
        val old = cursor
        cursor = row.coerceIn(0, rows - 1)
        anchor = cursor
        val shown = hasCursor
        hasCursor = true
        show()
        val visible = list.firstVisiblePosition..list.lastVisiblePosition
        val view = if (touched) list.getChildAt(cursor - visible.first) else null
        if (view != null && view.top >= 0 && view.bottom <= list.height) {
            // The whole row is visible.
        } else if (cursor <= visible.first) {
            list.setSelection(cursor)
        } else if (cursor >= visible.last) {
            list.setSelection(maxOf(0, cursor - maxOf(0, visible.last - visible.first - 1)))
        }
        if (old != cursor || !shown) host.onCursorMoved(this)
    }

    /** Moves the cursor to the entry `name`; false when the panel does not show it. */
    fun select(name: String): Boolean {
        val at = entries.indexOfFirst { it.name == name }
        if (at >= 0) moveTo(at + if (hasParent) 1 else 0, true)
        return at >= 0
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
        val began = SystemClock.uptimeMillis()
        // Showing hidden files, or not, changes nothing on the disk.
        val old = listing.entries.takeIf { loaded && target == path && used.hidden == shownHidden }
        thread(name = "panel") {
            var found = target
            var sorted = emptyList<Entry>()
            val result = try {
                found = resolve()
                Listing.read(found, used.hidden).also { sorted = arranged(it.entries, used) }
            } catch (error: RuntimeException) {
                Listing(error.message ?: "chyba", "", null, emptyList())
            }
            val since = if (old == null || hasSameFiles(old, result.entries)) null else began
            post { if (run == generation) arrived(found, select, result, sorted, used, since) }
        }
    }

    /** `since` is when the reading began if it found that the files have changed. */
    private fun arrived(target: String, select: String?, result: Listing, sorted: List<Entry>, used: Settings, since: Long?) {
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
        shownHidden = used.hidden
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
        if (isTable) hasCursor = true
        show()
        if (at >= 0) {
            list.setSelection(maxOf(0, at - 2))
        } else if (moved) {
            list.setSelection(0)
        }
        host.onChanged(this)
        if (hasCursor) host.onCursorMoved(this)
        if (since != null && !moved) host.onFilesChanged(this, since)
        follow()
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
        if (isTable) showTable()
    }

    // The table for tablets

    /** Switches between the list for fingers and the dense table with columns. */
    fun setLook(table: Boolean, look: Look) {
        if (isTable == table && this.look == look) return
        if (isTable != table) hasCursor = table && loaded
        isTable = table
        this.look = look
        val first = list.firstVisiblePosition
        val padding = if (table) dp(3) else dp(6)
        pathView.setPadding(dp(12), padding * 5 / 3, dp(12), padding * 5 / 3)
        status.setPadding(if (table) dp(8) else dp(12), padding, dp(12), padding)
        status.setTextSize(TypedValue.COMPLEX_UNIT_SP, if (table) smallFont else 12f)
        info.setTextSize(TypedValue.COMPLEX_UNIT_SP, smallFont)
        header.visibility = if (table) VISIBLE else GONE
        info.visibility = header.visibility
        list.dividerHeight = if (table) 0 else 1
        fitColumns()
        // Rows of the other look must not be used again.
        list.adapter = Adapter()
        list.setSelection(first)
        if (loaded) show()
        follow()
    }

    private val smallFont get() = maxOf(10, look.fontSize - 2).toFloat()

    private fun fitColumns() {
        columns = if (isTable) fitting(columnWidths(context, look), width - dp(16), dp(look.fontSize * 12)) else emptyMap()
        header.removeAllViews()
        if (!isTable) return
        header.setPadding(dp(8), 0, dp(8), 0)
        header.addView(heading("Název", SortBy.NAME, Gravity.START), LayoutParams(0, LayoutParams.WRAP_CONTENT, 1f))
        for ((column, width) in columns) {
            header.addView(heading(column.label, column.sort, if (column == Column.SIZE) Gravity.END else Gravity.START), LayoutParams(width, LayoutParams.WRAP_CONTENT))
        }
    }

    private fun heading(label: String, sort: SortBy?, side: Int) = TextView(context).apply {
        text = label
        tag = sort
        gravity = side or Gravity.CENTER_VERTICAL
        minHeight = dp(30)
        isSingleLine = true
        setTextSize(TypedValue.COMPLEX_UNIT_SP, smallFont)
        setTextColor(context.getColor(R.color.secondary))
        if (sort != SortBy.NAME && side == Gravity.START) setPadding(dp(12), 0, 0, 0)
        if (sort != null) {
            setBackgroundResource(context.selectable())
            setOnClickListener { host.onSort(this@PanelView, sort) }
        }
    }

    override fun onSizeChanged(width: Int, height: Int, oldWidth: Int, oldHeight: Int) {
        super.onSizeChanged(width, height, oldWidth, oldHeight)
        // Views must not change while they are being laid out.
        if (isTable && width != oldWidth) post {
            fitColumns()
            show()
        }
    }

    /** The headings with the order and the line about the file under the cursor. */
    private fun showTable() {
        for (at in 0 until header.childCount) {
            val view = header.getChildAt(at) as TextView
            val sort = view.tag as SortBy? ?: continue
            val label = if (sort == SortBy.NAME) "Název" else Column.entries.first { it.sort == sort }.label
            view.text = if (sort != settings.sort) label else "$label ${if (settings.descending) "▼" else "▲"}"
        }
        val entry = current
        info.text = if (entry == null) {
            if (loaded && hasParent) "Nadřazená složka" else ""
        } else {
            val link = if (entry.link.isEmpty()) "" else " → ${entry.link}"
            listOf(entry.name + link, sizeOf(entry), dateOf(entry), entry.permissions).filter { it.isNotEmpty() }.joinToString("   ")
        }
    }

    private fun sizeOf(entry: Entry) = if (entry.isDirectory) "" else Formatter.formatShortFileSize(context, entry.size)

    private fun dateOf(entry: Entry) = entry.modified?.let { Date(it * 1000) }?.let { "${dateFormat.format(it)} ${timeFormat.format(it)}" }.orEmpty()

    // Changes made by other applications

    /** Told about changes in `path` from another thread. */
    private inner class Follower(val path: String) : () -> Unit {
        override fun invoke() {
            post { if (watched === this) noticed() }
        }
    }

    private var isWatching = false
    private var watched: Follower? = null
    private var hasChanged = false
    private val changed = Runnable {
        hasChanged = false
        // Searching does not read the panels at its end, so nothing is forgotten here.
        if (host.isWorking) noticed() else refresh()
    }

    /** Whether the table is to follow changes on the disk; not in a window that is not visible. */
    fun watch(on: Boolean) {
        isWatching = on
        follow()
    }

    private fun follow() {
        val target = path.takeIf { isWatching && isTable && loaded && !isRemote(path) && !inArchive }
        if (watched?.path == target) return
        watched?.let(Watch::remove)
        watched = target?.let(::Follower)?.also { Watch.add(target, it) }
    }

    /** Many changes at once are read together. */
    private fun noticed() {
        if (hasChanged) return
        hasChanged = true
        postDelayed(changed, 700)
    }

    private class Row(val icon: ImageView, val name: TextView, val detail: TextView)

    private class TableRow(val icon: ImageView, val name: TextView, val cells: Map<Column, TextView>)

    private inner class Adapter : BaseAdapter() {
        override fun getCount() = entries.size + if (hasParent) 1 else 0
        override fun getItem(position: Int) = entryAt(position)
        override fun getItemId(position: Int) = position.toLong()

        override fun getView(position: Int, recycled: View?, parent: ViewGroup) =
            if (isTable) tableRow(position, recycled) else fingerRow(position, recycled)

        private fun tableRow(position: Int, recycled: View?): View {
            val view = recycled ?: createTableRow()
            val row = view.tag as TableRow
            val entry = entryAt(position)
            view.setBackgroundColor(
                if (position != cursor) Color.TRANSPARENT else context.getColor(if (isActive) R.color.active else R.color.bar),
            )
            val isMarked = entry != null && entry.path in marked
            row.icon.setImageResource(
                when {
                    entry == null -> R.drawable.ic_up
                    entry.isDirectory -> R.drawable.ic_folder
                    entry.isArchive -> R.drawable.ic_archive
                    else -> R.drawable.ic_file
                },
            )
            row.icon.contentDescription = if (isMarked) "Označeno" else null
            row.name.text = entry?.name ?: ".."
            for ((column, cell) in row.cells) {
                val width = columns[column]
                cell.visibility = if (width == null) GONE else VISIBLE
                if (width == null) continue
                if (cell.layoutParams.width != width) cell.layoutParams = LayoutParams(width, LayoutParams.WRAP_CONTENT)
                cell.text = if (entry == null) "" else when (column) {
                    Column.SIZE -> sizeOf(entry)
                    Column.DATE -> dateOf(entry)
                    Column.EXTENSION -> entry.extension
                    Column.PERMISSIONS -> entry.permissions
                }
            }
            for (text in row.cells.values + row.name) {
                text.setTextColor(context.getColor(if (isMarked) R.color.marked else R.color.text))
                text.typeface = if (isMarked) Typeface.DEFAULT_BOLD else Typeface.DEFAULT
                text.alpha = if (entry != null && entry.name.startsWith(".")) 0.6f else 1f
            }
            return view
        }

        private fun createTableRow(): View {
            val size = TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_SP, look.fontSize * 1.3f, resources.displayMetrics).toInt()
            val icon = ImageView(context).apply { scaleType = ImageView.ScaleType.FIT_CENTER }
            fun text() = TextView(context).apply {
                setTextSize(TypedValue.COMPLEX_UNIT_SP, look.fontSize.toFloat())
                isSingleLine = true
                ellipsize = TextUtils.TruncateAt.END
            }
            val name = text().apply {
                ellipsize = TextUtils.TruncateAt.MIDDLE
                setPadding(dp(8), 0, 0, 0)
            }
            val cells = Column.entries.associateWith { column ->
                text().apply { if (column == Column.SIZE) gravity = Gravity.END else setPadding(dp(12), 0, 0, 0) }
            }
            return LinearLayout(context).apply {
                gravity = Gravity.CENTER_VERTICAL
                setPadding(dp(8), dp(4), dp(8), dp(4))
                addView(icon, LayoutParams(size, size))
                addView(name, LayoutParams(0, LayoutParams.WRAP_CONTENT, 1f))
                cells.values.forEach { addView(it, LayoutParams(0, LayoutParams.WRAP_CONTENT)) }
                tag = TableRow(icon, name, cells)
            }
        }

        private fun fingerRow(position: Int, recycled: View?): View {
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
