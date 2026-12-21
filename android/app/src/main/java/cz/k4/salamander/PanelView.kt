package cz.k4.salamander

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Typeface
import android.text.TextUtils
import android.text.format.DateFormat
import android.text.format.Formatter
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.BaseAdapter
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ListView
import android.widget.TextView
import java.text.Collator
import java.util.Date
import java.util.concurrent.Executors

enum class SortBy(val label: String) { NAME("Jméno"), EXTENSION("Přípona"), SIZE("Velikost"), DATE("Datum") }

/** What the panels share. */
class Settings {
    var sort = SortBy.NAME
    var descending = false
    var hidden = false
}

/** One of the two panels: path, list of files and a status line. */
@SuppressLint("ViewConstructor")
class PanelView(context: Context, private val settings: Settings, private val host: Host) : LinearLayout(context) {
    interface Host {
        fun onActivated(panel: PanelView)
        fun onOpen(panel: PanelView, entry: Entry)
        fun onPathClicked(panel: PanelView)
        fun onChanged(panel: PanelView)
    }

    var path = "/"
        private set
    val marked = LinkedHashSet<String>()
    private var listing = Listing("", "", null, emptyList())
    private var entries: List<Entry> = emptyList()
    private var generation = 0

    /** Directory being opened, or the one shown. */
    private var wanted = "/"
    private val worker = Executors.newSingleThreadExecutor()

    private val pathView = TextView(context)
    private val list = ListView(context)
    private val message = TextView(context)
    private val status = TextView(context)
    private val dateFormat = DateFormat.getDateFormat(context)
    private val timeFormat = DateFormat.getTimeFormat(context)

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
        list.setOnItemClickListener { _, _, position, _ ->
            host.onActivated(this)
            val entry = entryAt(position)
            when {
                entry == null -> goUp()
                marked.isNotEmpty() -> toggle(entry)
                else -> host.onOpen(this, entry)
            }
        }
        list.setOnItemLongClickListener { _, _, position, _ ->
            host.onActivated(this)
            entryAt(position)?.let { toggle(it) }
            true
        }
        addView(list, LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f))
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

    private fun dp(value: Int) = (value * resources.displayMetrics.density).toInt()

    /** The first row leads to the parent directory. */
    private val hasParent get() = path != "/"

    private fun entryAt(position: Int): Entry? = entries.getOrNull(if (hasParent) position - 1 else position)

    fun setActive(active: Boolean) {
        val color = context.getColor(if (active) R.color.active else R.color.bar)
        pathView.setBackgroundColor(color)
        status.setBackgroundColor(color)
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
    fun open(target: String, select: String? = null) {
        val run = ++generation
        wanted = target
        val hidden = settings.hidden
        worker.execute {
            val result = try {
                Listing.read(target, hidden)
            } catch (error: RuntimeException) {
                Listing(error.message ?: "chyba", "", null, emptyList())
            }
            post {
                if (run != generation) return@post
                if (result.error.isNotEmpty() && target != path) {
                    wanted = path
                    android.widget.Toast.makeText(context, "$target: ${result.error}", android.widget.Toast.LENGTH_LONG).show()
                    return@post
                }
                val moved = target != path
                if (moved) marked.clear()
                path = target
                listing = result
                marked.retainAll(result.entries.mapTo(HashSet()) { it.path })
                sort()
                val at = select?.let { name -> entries.indexOfFirst { it.name == name } } ?: -1
                if (at >= 0) {
                    list.setSelection(maxOf(0, at - 2))
                } else if (moved) {
                    list.setSelection(0)
                }
                host.onChanged(this)
            }
        }
    }

    fun refresh() = open(wanted)

    fun sort() {
        val collator = Collator.getInstance()
        val byName = Comparator<Entry> { a, b -> collator.compare(a.name, b.name) }.thenBy { it.name }
        var order = when (settings.sort) {
            SortBy.NAME -> byName
            SortBy.EXTENSION -> compareBy<Entry> { it.extension }.then(byName)
            SortBy.SIZE -> compareBy<Entry> { it.size }.then(byName)
            SortBy.DATE -> compareBy<Entry> { it.modified ?: Long.MIN_VALUE }.then(byName)
        }
        if (settings.descending) order = order.reversed()
        entries = listing.entries.sortedWith(compareBy<Entry> { !it.isDirectory }.then(order))
        show()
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

    /** Marked entries in the order of the list. */
    fun selection(): List<Entry> = entries.filter { it.path in marked }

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
        status.text = parts.joinToString("  ·  ")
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
