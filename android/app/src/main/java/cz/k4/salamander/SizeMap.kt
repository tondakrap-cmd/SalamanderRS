package cz.k4.salamander

import android.annotation.SuppressLint
import android.content.Context
import android.content.res.Configuration
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.RectF
import android.os.SystemClock
import android.text.TextPaint
import android.text.TextUtils
import android.text.format.Formatter
import android.util.TypedValue
import android.view.GestureDetector
import android.view.MotionEvent
import android.view.View
import android.widget.LinearLayout
import android.widget.TextView
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicInteger
import kotlin.concurrent.thread

/** One rectangle of the map; a directory precedes everything inside it. */
class MapCell(
    /** Index of the directory around it, or -1. */
    val parent: Int,
    val name: String,
    /** `d`irectory, `r`est of small items or the index in [MapLayout.KINDS]. */
    val kind: String,
    val size: Long,
    val files: Long,
    val depth: Int,
    val header: Float,
    val area: RectF,
) {
    val isDirectory get() = kind == "d"
    val isRest get() = kind == "r"
}

/** An answer of `layout` in src/size_map.rs. */
class MapLayout(answer: String) {
    private val fields = answer.split('\u0000')
    val state = fields[0]
    private val isFull = fields.size >= HEAD + KINDS.size
    private fun number(at: Int) = if (isFull) fields[at].toLong() else 0
    val error = if (isFull) fields[1] else ""

    /** Everything read so far. */
    val readFiles = number(2)
    val readSize = number(3)
    val unreadable = number(4)

    /** The shown directory. */
    val size = number(5)
    val files = number(6)
    val sizes = KINDS.indices.map { number(HEAD + it) }

    val cells = (HEAD + KINDS.size until fields.size step CELL).map { at ->
        val (x, y, width, height) = (7..10).map { fields[at + it].toFloat() }
        MapCell(
            fields[at].toIntOrNull() ?: -1, fields[at + 1], fields[at + 2], fields[at + 3].toLong(), fields[at + 4].toLong(),
            fields[at + 5].toInt(), fields[at + 6].toFloat(), RectF(x, y, x + width, y + height),
        )
    }

    /** The innermost cell at a point. */
    fun at(x: Float, y: Float) = cells.indexOfLast { x >= it.area.left && y >= it.area.top && x < it.area.right && y < it.area.bottom }

    /** The names from the shown directory to a cell. */
    fun names(index: Int): List<String> = generateSequence(cells[index]) { cells.getOrNull(it.parent) }.map { it.name }.toList().asReversed()

    fun share(size: Long) = "%.1f %%".format(if (this.size == 0L) 0.0 else size * 100.0 / this.size)

    companion object {
        private const val HEAD = 7
        private const val CELL = 11

        /** In the order of `Category::ALL` in src/treemap.rs, with the colours from src/treemap_ui.rs. */
        val KINDS = listOf(
            "Video" to 0xffe87d7d, "Obrázky" to 0xff7fb8f0, "Hudba" to 0xffcf96e6, "Archivy" to 0xffe5a86b,
            "Dokumenty" to 0xff9fd082, "Texty a kód" to 0xff72ccc6, "Programy" to 0xffecd07a, "Ostatní" to 0xffb9bec9,
        ).map { (label, color) -> label to color.toInt() }
    }
}

/** `path` relative to `root`, or null when it is elsewhere. */
fun relativeTo(root: String, path: String): String? = when {
    path == root -> ""
    path.startsWith("${root.trimEnd('/')}/") -> path.substring(root.trimEnd('/').length + 1)
    else -> null
}

/** Decides when sizes are to be read again because the files have changed. Times are in milliseconds. */
class MapAge {
    private var began = 0L
    private var took = 0L
    private var isReading = false
    private var isOld = false

    fun begin(now: Long) {
        began = now
        isReading = true
        isOld = false
    }

    fun finish(now: Long) {
        if (isReading) took = now - began
        isReading = false
    }

    /** A change was found by something that began at `since`; what began later knows about it. */
    fun changed(since: Long) {
        if (since > began) isOld = true
    }

    /**
     * How long to wait before the next reading, or null when there is no reason for it. More changes
     * usually follow, and files that change all the time must not keep the storage busy.
     */
    fun delay(): Long? = if (isOld && !isReading) minOf(2_000 + 4 * took, 60_000) else null
}

/** Shows what takes space in the directory of the active panel, in place of the other one. */
@SuppressLint("ViewConstructor")
class SizeMapPane(context: Context, private val host: Host) : LinearLayout(context) {
    interface Host {
        /**
         * The entry `name` of the shown directory was tapped, or something inside it. Returns false
         * when it cannot be selected in the panel, whose selection the operations work with.
         */
        fun onPicked(name: String): Boolean

        /** Goes to a directory, to the entry `select` when it is given. */
        fun onEnter(path: String, select: String?)

        /** Something is just changing files. */
        val isWorking: Boolean
    }

    private val title = TextView(context)
    private val map = MapView(context)
    private val info = TextView(context)

    private var id = ""

    /** The directory that was read for the map, and the one shown. */
    private var root: String? = null
    private var path = ""
    private var layout = MapLayout("scan")

    /** The map of the same directory before a change, shown until the new one is complete. */
    private var isReplacing = false

    /** What the operations of the panel work with, and the cell that was tapped. */
    private var chosen = emptySet<String>()
    private var picked = -1
    private var generation = 0
    private val again = Runnable { ask() }
    private val age = MapAge()
    private var isPlanned = false
    private val due = Runnable {
        isPlanned = false
        // Searching does not read the map at its end, so nothing is forgotten here.
        if (host.isWorking) plan() else rescan()
    }

    init {
        orientation = VERTICAL
        setBackgroundColor(context.getColor(R.color.background))
        for (view in listOf(title, info)) {
            view.setPadding(dp(12f).toInt(), dp(6f).toInt(), dp(12f).toInt(), dp(6f).toInt())
            view.isSingleLine = true
            view.ellipsize = TextUtils.TruncateAt.MIDDLE
            view.setTextSize(TypedValue.COMPLEX_UNIT_SP, 12f)
            view.setBackgroundColor(context.getColor(R.color.bar))
            view.setTextColor(context.getColor(R.color.text))
        }
        addView(title)
        addView(map, LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f))
        addView(info)
    }

    private fun dp(value: Float) = value * resources.displayMetrics.density

    private fun size(bytes: Long) = Formatter.formatShortFileSize(context, bytes)

    /** Shows the directory `target`; it is read only when it is not a part of the last one. */
    fun follow(target: String) {
        if (target == path && root != null) return
        path = target
        picked = -1
        if (root?.let { relativeTo(it, target) } == null) scan(false) else ask()
    }

    /** Reads the sizes again, the files have changed. */
    fun rescan() {
        if (root != null) scan(layout.cells.isNotEmpty())
    }

    /** Something in `directory` is different, which was found by a reading that began at `since`. */
    fun changed(directory: String, since: Long) {
        if (relativeTo(root ?: return, directory) == null) return
        age.changed(since)
        plan()
    }

    /** Other applications could do anything while this one was not visible. */
    fun changedMeanwhile() {
        val root = root ?: return
        if (!isRemote(root)) changed(root, SystemClock.uptimeMillis())
    }

    private fun plan() {
        if (isPlanned) return
        isPlanned = postDelayed(due, age.delay() ?: return)
    }

    private fun scan(replace: Boolean) {
        removeCallbacks(due)
        isPlanned = false
        age.begin(SystemClock.uptimeMillis())
        val old = id
        val target = path
        id = NUMBERS.incrementAndGet().toString()
        val new = id
        root = target
        isReplacing = replace
        if (!replace) show(MapLayout("scan"), null)
        Core.openMap(new)
        thread(name = "map", isDaemon = true) {
            if (old.isNotEmpty()) Core.closeMap(old)
            Core.scanMap(new, target)
        }
        ask()
    }

    /** Stops the reading; nothing can be shown afterwards. */
    fun close() {
        generation++
        removeCallbacks(again)
        removeCallbacks(due)
        root = null
        val old = id
        id = ""
        // A drawing in progress would hold up the UI thread.
        thread(name = "map") { Core.closeMap(old) }
    }

    /** Asks for the map as it is now and, while it is being read, again a moment later. */
    private fun ask() {
        removeCallbacks(again)
        val shown = relativeTo(root ?: return, path) ?: return
        if (map.width == 0 || map.height == 0) return
        val run = ++generation
        val (asked, brush) = id to map.brush()
        DRAWING.execute {
            val answer = MapLayout(Core.layoutMap(asked, shown, brush.width.toFloat(), brush.mapHeight, brush.line, dp(1f)))
            val drawn = if (answer.cells.isEmpty()) null else brush.draw(answer)
            post {
                if (run != generation) return@post
                // The panel went to a directory that was not there when the map was read.
                if (answer.state == "missing") return@post scan(false)
                val isDone = answer.state == "done"
                if (isDone || !isReplacing) show(answer, drawn)
                if (isDone) {
                    isReplacing = false
                    age.finish(SystemClock.uptimeMillis())
                    plan()
                } else {
                    postDelayed(again, 400)
                }
            }
        }
    }

    private fun show(answer: MapLayout, drawn: Bitmap?) {
        val name = layout.takeIf { picked >= 0 }?.names(picked)
        layout = answer
        map.drawing = drawn
        // The map grows while it is read, so the tapped cell may have moved.
        picked = if (name == null) -1 else answer.cells.indices.firstOrNull { answer.cells[it].name == name.last() && answer.names(it) == name } ?: -1
        val amount = if (answer.state == "done") {
            "${size(answer.size)}, souborů: ${answer.files}"
        } else {
            "počítám… ${size(answer.readSize)}, souborů: ${answer.readFiles}"
        }
        val rest = if (answer.unreadable == 0L) "" else "  ·  nepřístupných složek: ${answer.unreadable}"
        title.text = "Mapa velikostí: ${placeName(path)}  ·  $amount$rest"
        map.note = when {
            answer.cells.isNotEmpty() -> ""
            answer.error.isNotEmpty() -> answer.error
            answer.state == "done" -> "Nic tu nezabírá místo."
            else -> "Počítám velikosti…"
        }
        mark()
    }

    /** The operations of the panel work with `names`: with the marked entries, or with the one under the cursor. */
    fun select(names: Set<String>) {
        if (names == chosen) return
        chosen = names
        if (picked >= 0 && names != setOf(layout.names(picked).first())) picked = -1
        mark()
    }

    private fun mark() {
        val own = layout.cells.indices.filter { layout.cells[it].run { parent < 0 && !isRest && name in chosen } }
        map.frames = (own + picked).filter { it >= 0 }.distinct().map { layout.cells[it].area }
        val cell = layout.cells.getOrNull(if (picked >= 0) picked else own.firstOrNull() ?: -1)
        info.text = when {
            chosen.size > 1 && picked < 0 -> "Označeno: ${chosen.size}. Klepnutí označení zruší a vybere jednu položku."
            cell == null -> "Klepnutí vybere, dvojí klepnutí otevře."
            cell.isRest -> "Menší položky: ${cell.files}  ·  ${size(cell.size)}  ·  ${layout.share(cell.size)}"
            else -> {
                val files = if (cell.isDirectory) "  ·  souborů: ${cell.files}" else ""
                "${layout.names(layout.cells.indexOf(cell)).joinToString("/")}  ·  ${size(cell.size)}  ·  ${layout.share(cell.size)}$files"
            }
        }
        map.contentDescription = "${title.text}. ${info.text}"
        map.invalidate()
    }

    private fun tapped(index: Int) {
        if (index < 0) return
        val first = layout.names(index).first()
        val isRest = layout.cells[index].isRest && layout.cells[index].parent < 0
        // The frame must not be around something else than what would be copied or deleted.
        if (!isRest && !host.onPicked(first)) return
        picked = index
        if (!isRest) chosen = setOf(first)
        mark()
    }

    private fun opened(index: Int) {
        val cell = layout.cells.getOrNull(index) ?: return
        val names = layout.names(index)
        val directory = (if (cell.isDirectory) names else names.dropLast(1)).fold(path) { at, name -> join(at, name) }
        when {
            cell.isDirectory -> host.onEnter(directory, null)
            cell.isRest -> if (directory != path) host.onEnter(directory, null)
            else -> host.onEnter(directory, cell.name)
        }
    }

    /** Draws a map outside the UI thread; it has everything it needs from the view. */
    private class Brush(val width: Int, val height: Int, density: Float, letters: Float, isDark: Boolean, textColor: Int, private val size: (Long) -> String) {
        private val onColors = TextPaint(Paint.ANTI_ALIAS_FLAG).apply { textSize = letters; color = 0xff171a21.toInt() }
        private val plain = TextPaint(onColors).apply { color = textColor }
        private val fill = Paint()
        private val shades = (if (isDark) listOf(0x45, 0x5c) else listOf(0xd6, 0xbd)).map { Color.rgb(it, it, it) }
        private val pad = 4 * density
        private val edge = maxOf(1f, density / 2)
        private val rise = -onColors.fontMetrics.ascent
        val line = onColors.fontMetrics.run { descent - ascent }
        private val legend = if (height > line * 6) line + 6 * density else 0f
        val mapHeight = height - legend

        fun draw(layout: MapLayout): Bitmap {
            val bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
            val canvas = Canvas(bitmap)
            layout.cells.forEach { cell(canvas, it) }
            if (legend > 0) legend(canvas, layout.sizes)
            return bitmap
        }

        private fun text(canvas: Canvas, text: String, x: Float, top: Float, space: Float, paint: TextPaint) {
            canvas.drawText(TextUtils.ellipsize(text.replace('\n', ' '), paint, space, TextUtils.TruncateAt.END).toString(), x, top + rise, paint)
        }

        private fun cell(canvas: Canvas, cell: MapCell) {
            val area = cell.area
            val space = area.width() - 2 * pad
            if (cell.isDirectory) {
                // Two shades tell nested directories apart.
                fill.color = shades[cell.depth % 2]
                canvas.drawRect(area, fill)
                if (cell.header > 0) text(canvas, "${cell.name}  ${size(cell.size)}", area.left + pad, area.top + edge, space, plain)
                return
            }
            val color = cell.kind.toIntOrNull()?.let { MapLayout.KINDS[it].second } ?: 0xff9aa0a8.toInt()
            fill.color = Color.rgb(Color.red(color) * 72 / 100, Color.green(color) * 72 / 100, Color.blue(color) * 72 / 100)
            canvas.drawRect(area, fill)
            fill.color = color
            canvas.drawRect(area.left, area.top, area.right - edge, area.bottom - edge, fill)
            if (space < line * 1.8f || area.height() < line + 2 * edge) return
            text(canvas, if (cell.isRest) "Menší položky: ${cell.files}" else cell.name, area.left + pad, area.top + edge, space, onColors)
            if (area.height() >= 2 * line + 4 * edge) text(canvas, size(cell.size), area.left + pad, area.top + line + edge, space, onColors)
        }

        /** The kinds of files that are there, the largest first, as far as they fit. */
        private fun legend(canvas: Canvas, sizes: List<Long>) {
            val square = line * 0.65f
            var x = pad
            for (kind in sizes.indices.filter { sizes[it] > 0 }.sortedByDescending { sizes[it] }) {
                val label = "${MapLayout.KINDS[kind].first} ${size(sizes[kind])}"
                val length = plain.measureText(label)
                if (x + square + pad + length > width) break
                val top = mapHeight + (legend - square) / 2
                fill.color = MapLayout.KINDS[kind].second
                canvas.drawRect(x, top, x + square, top + square, fill)
                canvas.drawText(label, x + square + pad, mapHeight + (legend - line) / 2 + rise, plain)
                x += square + 4 * pad + length
            }
        }
    }

    private inner class MapView(context: Context) : View(context) {
        var drawing: Bitmap? = null
        var frames = emptyList<RectF>()
        var note = ""
        private val frame = Paint().apply { style = Paint.Style.STROKE }
        private val letters = TextPaint(Paint.ANTI_ALIAS_FLAG).apply {
            textSize = TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_SP, 12f, resources.displayMetrics)
            color = context.getColor(R.color.secondary)
            textAlign = Paint.Align.CENTER
        }
        private val gestures = GestureDetector(context, object : GestureDetector.SimpleOnGestureListener() {
            override fun onDown(event: MotionEvent) = true

            override fun onSingleTapUp(event: MotionEvent): Boolean {
                tapped(layout.at(event.x, event.y))
                return true
            }

            override fun onDoubleTap(event: MotionEvent): Boolean {
                opened(layout.at(event.x, event.y))
                return true
            }
        })

        fun brush() = Brush(
            width, height, resources.displayMetrics.density, letters.textSize,
            resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK == Configuration.UI_MODE_NIGHT_YES,
            context.getColor(R.color.text),
        ) { size(it) }

        @SuppressLint("ClickableViewAccessibility") // The panel offers the same files as a list.
        override fun onTouchEvent(event: MotionEvent) = gestures.onTouchEvent(event)

        override fun onSizeChanged(width: Int, height: Int, oldWidth: Int, oldHeight: Int) = ask()

        override fun onDraw(canvas: Canvas) {
            drawing?.let { canvas.drawBitmap(it, 0f, 0f, null) }
            if (note.isNotEmpty()) canvas.drawText(note, width / 2f, height / 2f, letters)
            for (area in frames) {
                // A tiny item gets a larger frame, and two colours are visible on any other.
                val grow = maxOf(0f, (dp(14f) - minOf(area.width(), area.height())) / 2)
                for ((color, inset, thickness) in listOf(Triple(0xffe01221.toInt(), 1f, 2f), Triple(Color.WHITE, 2.5f, 1f))) {
                    frame.color = color
                    frame.strokeWidth = dp(thickness)
                    canvas.drawRect(
                        area.left - grow + dp(inset), area.top - grow + dp(inset), area.right + grow - dp(inset), area.bottom + grow - dp(inset), frame,
                    )
                }
            }
        }
    }

    private companion object {
        val NUMBERS = AtomicInteger()
        val DRAWING = Executors.newSingleThreadExecutor { work -> Thread(work, "map drawing").apply { isDaemon = true } }
    }
}
