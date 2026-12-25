package cz.k4.salamander

import android.annotation.SuppressLint
import android.app.Activity
import android.content.Context
import android.content.SharedPreferences
import android.graphics.Paint
import android.graphics.Typeface
import android.os.Build
import android.text.TextUtils
import android.text.format.DateFormat
import android.util.TypedValue
import android.view.Gravity
import android.view.KeyEvent
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.BaseAdapter
import android.widget.HorizontalScrollView
import android.widget.LinearLayout
import android.widget.ListPopupWindow
import android.widget.TextView
import java.util.Date

/** The look for tablets, the same in all windows. */
data class Look(
    /** Whether the user wants it; null leaves the choice to the size of the display. */
    val wanted: Boolean? = null,
    /** Size of the letters in the panels in sp. */
    val fontSize: Int = 14,
    val extension: Boolean = false,
    val permissions: Boolean = false,
    /** The buttons F2 to F8 at the bottom. */
    val buttons: Boolean = true,
) {
    /** Two tables need space, so a narrow window always looks as on a phone. */
    fun isTable(windowWidth: Int, displayWidth: Int) = windowWidth >= WIDE && (wanted ?: (displayWidth >= WIDE))

    fun save(preferences: SharedPreferences) = preferences.edit().apply {
        if (wanted == null) remove("table") else putBoolean("table", wanted)
        putInt("font", fontSize)
        putBoolean("extension", extension)
        putBoolean("permissions", permissions)
        putBoolean("buttons", buttons)
    }.apply()

    companion object {
        /** Width in dp from which both panels are visible, and the shorter side of a tablet. */
        const val WIDE = 600
        val FONT_SIZES = 10..24

        fun load(preferences: SharedPreferences) = Look(
            if (preferences.contains("table")) preferences.getBoolean("table", true) else null,
            preferences.getInt("font", 14).coerceIn(FONT_SIZES),
            preferences.getBoolean("extension", false),
            preferences.getBoolean("permissions", false),
            preferences.getBoolean("buttons", true),
        )

        /** The shorter side of the whole display in dp; a window may be smaller. */
        fun displayWidth(activity: Activity): Int {
            val window = activity.resources.configuration.smallestScreenWidthDp
            if (Build.VERSION.SDK_INT < 30) return window
            val bounds = activity.getSystemService(WindowManager::class.java).maximumWindowMetrics.bounds
            return maxOf(window, (minOf(bounds.width(), bounds.height()) / activity.resources.displayMetrics.density).toInt())
        }
    }
}

/** What the table shows next to the name; the last ones give way first in a narrow panel. */
enum class Column(val label: String, val sort: SortBy?) {
    SIZE("Velikost", SortBy.SIZE),
    DATE("Změněno", SortBy.DATE),
    EXTENSION("Příp.", SortBy.EXTENSION),
    PERMISSIONS("Práva", null),
}

/** The columns that fit when at least `name` is left for the name. */
fun fitting(columns: Map<Column, Int>, width: Int, name: Int): Map<Column, Int> {
    val shown = LinkedHashMap<Column, Int>()
    for (column in Column.entries) {
        val needed = columns[column] ?: continue
        if (shown.values.sum() + needed + name > width) break
        shown[column] = needed
    }
    return shown
}

/** Widths of the wanted columns in pixels, with the gap before each. */
fun columnWidths(context: Context, look: Look): Map<Column, Int> {
    val metrics = context.resources.displayMetrics
    val paint = Paint().apply {
        // Marked files are bold.
        typeface = Typeface.DEFAULT_BOLD
        textSize = TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_SP, look.fontSize.toFloat(), metrics)
    }
    val late = Date(1_861_912_680_000)
    val samples = mapOf(
        Column.SIZE to "888,8 MB",
        Column.DATE to "${DateFormat.getDateFormat(context).format(late)} ${DateFormat.getTimeFormat(context).format(late)}",
        Column.EXTENSION to "torrent",
        Column.PERMISSIONS to "drwxrwxrwx",
    )
    return samples.filterKeys { (it != Column.EXTENSION || look.extension) && (it != Column.PERMISSIONS || look.permissions) }
        .mapValues { (column, sample) ->
            (maxOf(paint.measureText(sample), paint.measureText("${column.label} ▲")) + 12 * metrics.density).toInt()
        }
}

class MenuEntry(val label: String, val keys: String = "", val checked: Boolean? = null, val action: () -> Unit)

/** The menus over the panels, as on the desktop. `content` is asked each time one opens; null is a line. */
@SuppressLint("ViewConstructor")
class TopMenu(context: Context, private val titles: List<String>, private val content: (Int) -> List<MenuEntry?>) : HorizontalScrollView(context) {
    private val bar = LinearLayout(context)

    init {
        setBackgroundColor(context.getColor(R.color.bar))
        isHorizontalScrollBarEnabled = false
        titles.forEachIndexed { index, title ->
            bar.addView(TextView(context).apply {
                text = title
                textSize = 14f
                gravity = Gravity.CENTER
                minHeight = dp(40)
                setPadding(dp(12), 0, dp(12), 0)
                setTextColor(context.getColor(R.color.text))
                setBackgroundResource(context.selectable())
                setOnClickListener { open(index) }
            })
        }
        addView(bar)
    }

    private fun dp(value: Int) = (value * resources.displayMetrics.density).toInt()

    fun open(index: Int) {
        val rows = Rows(content(index))
        val popup = ListPopupWindow(context).apply {
            anchorView = bar.getChildAt(index)
            isModal = true
            setAdapter(rows)
            setContentWidth(rows.width())
        }
        popup.setOnItemClickListener { _, _, position, _ ->
            popup.dismiss()
            rows.getItem(position)?.action?.invoke()
        }
        popup.show()
        popup.listView?.setOnKeyListener { _, code, event ->
            val step = when (code) {
                KeyEvent.KEYCODE_DPAD_LEFT -> -1
                KeyEvent.KEYCODE_DPAD_RIGHT -> 1
                else -> return@setOnKeyListener false
            }
            if (event.action == KeyEvent.ACTION_DOWN) {
                popup.dismiss()
                open(Math.floorMod(index + step, titles.size))
            }
            true
        }
    }

    private inner class Rows(private val entries: List<MenuEntry?>) : BaseAdapter() {
        override fun getCount() = entries.size
        override fun getItem(position: Int) = entries[position]
        override fun getItemId(position: Int) = position.toLong()
        override fun getViewTypeCount() = 2
        override fun getItemViewType(position: Int) = if (entries[position] == null) 1 else 0
        override fun areAllItemsEnabled() = false
        override fun isEnabled(position: Int) = entries[position] != null

        /** The widest row; the popup does not find it itself. */
        fun width(): Int {
            val any = MeasureSpec.makeMeasureSpec(0, MeasureSpec.UNSPECIFIED)
            return entries.indices.filter { entries[it] != null }.maxOf { getView(it, null, bar).apply { measure(any, any) }.measuredWidth }
        }

        override fun getView(position: Int, recycled: View?, parent: ViewGroup): View {
            val entry = entries[position] ?: return recycled ?: LinearLayout(context).apply {
                setPadding(0, dp(4), 0, dp(4))
                addView(View(context).apply { setBackgroundColor(context.getColor(R.color.secondary)); alpha = 0.3f }, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, maxOf(1, dp(1))))
            }
            val row = recycled as LinearLayout? ?: LinearLayout(context).apply {
                gravity = Gravity.CENTER_VERTICAL
                minimumHeight = dp(40)
                setPadding(dp(12), 0, dp(16), 0)
                addView(cell(R.color.accent), LinearLayout.LayoutParams(dp(22), LinearLayout.LayoutParams.WRAP_CONTENT))
                addView(cell(R.color.text), LinearLayout.LayoutParams(LinearLayout.LayoutParams.WRAP_CONTENT, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
                addView(cell(R.color.secondary).apply { setPadding(dp(28), 0, 0, 0) })
            }
            (row.getChildAt(0) as TextView).text = if (entry.checked == true) "✓" else ""
            (row.getChildAt(1) as TextView).text = entry.label
            (row.getChildAt(2) as TextView).text = entry.keys
            row.contentDescription = when (entry.checked) {
                true -> "${entry.label}, zapnuto"
                false -> "${entry.label}, vypnuto"
                null -> null
            }
            return row
        }

        private fun cell(color: Int) = TextView(context).apply {
            textSize = 14f
            isSingleLine = true
            ellipsize = TextUtils.TruncateAt.END
            setTextColor(context.getColor(color))
        }
    }
}

/** The background that answers a touch. */
fun Context.selectable(): Int = TypedValue().also { theme.resolveAttribute(android.R.attr.selectableItemBackground, it, true) }.resourceId
