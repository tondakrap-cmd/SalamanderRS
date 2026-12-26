package cz.k4.salamander

import android.Manifest
import android.app.Activity
import android.app.AlertDialog
import android.content.ActivityNotFoundException
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Intent
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.graphics.Typeface
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Environment
import android.os.storage.StorageManager
import android.provider.Settings as SystemSettings
import android.text.Editable
import android.text.InputType
import android.text.SpannableString
import android.text.TextUtils
import android.text.TextWatcher
import android.text.format.Formatter
import android.text.style.StyleSpan
import android.util.TypedValue
import android.view.ContextMenu
import android.view.DragEvent
import android.view.Gravity
import android.view.KeyEvent
import android.view.Menu
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.widget.ArrayAdapter
import android.widget.Button
import android.widget.CheckBox
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.PopupMenu
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import java.io.File
import java.io.IOException
import java.text.ParseException
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.concurrent.thread
import kotlin.math.abs

open class MainActivity : Activity(), PanelView.Host, SizeMapPane.Host {
    private var look = Look()

    /** The look for tablets: dense panels under a menu. */
    private var isTable = false
    private var topMenu: TopMenu? = null
    private lateinit var leftPanel: PanelView
    private lateinit var rightPanel: PanelView
    private lateinit var active: PanelView
    private lateinit var tabs: LinearLayout
    private lateinit var access: LinearLayout
    private lateinit var jobs: JobRunner
    private lateinit var waiting: Waiting
    private lateinit var updates: Updates
    private lateinit var cloud: CloudAccounts
    private lateinit var servers: Servers
    private lateinit var hotFolders: HotFolders

    /** Stands in for the other panel while the quick preview is on. */
    private var preview: PreviewPane? = null

    /** Or the size map; only one of them is there. */
    private var sizeMap: SizeMapPane? = null
    private val side: View? get() = preview ?: sizeMap
    private lateinit var more: View

    /** Files from another application that wait for the access to the storage. */
    private var shared: List<Uri> = emptyList()
    private var hadAccess = false

    private val other get() = if (active === leftPanel) rightPanel else leftPanel
    private val downloads get() = File(cacheDir, "cloud")
    private val received get() = File(cacheDir, "received")
    private val storage get() = Environment.getExternalStorageDirectory().path

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        // Files opened from the cloud and received by an earlier run. No other window uses them yet.
        if (Core.start(cacheDir.path, File(filesDir, "cloud-accounts").path) && state == null) {
            for (old in listOf(downloads, received)) {
                val away = File(cacheDir, "old-${old.name}-${System.nanoTime()}")
                old.renameTo(away)
            }
            thread(name = "cleanup") { cacheDir.listFiles { file -> file.name.startsWith("old-") }?.forEach { it.deleteRecursively() } }
        }
        windows.add(this)
        jobs = JobRunner(this)
        waiting = Waiting(this)
        updates = Updates(this, Core.version, jobs, waiting)
        hotFolders = HotFolders(getSharedPreferences("folders", MODE_PRIVATE))
        cloud = CloudAccounts(this, jobs, waiting) { active.open(it) }
        servers = Servers(this, waiting, { active.open(it) }, { viewText(it, end = true) }) { root ->
            for (panel in listOf(leftPanel, rightPanel)) if ("${panel.lasting}/".startsWith("$root/")) panel.open(storage)
        }
        val saved = getPreferences(MODE_PRIVATE)
        look = Look.load(getSharedPreferences("look", MODE_PRIVATE))
        val settings = Settings(
            SortBy.entries.getOrElse(saved.getInt("sort", 0)) { SortBy.NAME },
            saved.getBoolean("descending", false),
            saved.getBoolean("hidden", false),
        )
        leftPanel = PanelView(this, settings, this)
        rightPanel = PanelView(
            this,
            settings.copy(
                sort = SortBy.entries.getOrElse(saved.getInt("sortRight", -1)) { settings.sort },
                descending = saved.getBoolean("descendingRight", settings.descending),
            ),
            this,
        )
        for (panel in listOf(leftPanel, rightPanel)) {
            registerForContextMenu(panel)
            // Only the mouse opens it, holding a finger marks files.
            panel.isLongClickable = false
            panel.setOnDragListener { _, event -> onDragEvent(panel, event) }
        }
        active = if (saved.getBoolean("right", false)) rightPanel else leftPanel
        buildLayout()
        hadAccess = hasAccess()
        openInitial(state)
        if (state == null) receive(intent)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        receive(intent)
    }

    /** onResume follows. */
    private fun receive(intent: Intent) {
        // Returning from the list of recent applications brings the old intent again.
        if (intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY != 0) return
        Received.of(intent).ifEmpty { null }?.let { shared = it }
    }

    override fun onSaveInstanceState(state: Bundle) {
        super.onSaveInstanceState(state)
        state.putString("leftPath", leftPanel.lasting)
        state.putString("rightPath", rightPanel.lasting)
    }

    private fun openInitial(state: Bundle? = null) {
        val saved = getPreferences(MODE_PRIVATE)
        // A new window begins where the one that opened it was.
        val given = state ?: intent.extras.takeIf { this is WindowActivity }
        for ((panel, key) in listOf(leftPanel to "leftPath", rightPanel to "rightPath")) {
            // A server could ask for a password before the user wants anything from it.
            panel.start((given?.getString(key) ?: saved.getString(key, null))?.takeUnless(::isServer) ?: storage, storage)
        }
        showActive()
    }

    override fun onResume() {
        super.onResume()
        Prompts.attach(this)
        val now = hasAccess()
        access.visibility = if (now) View.GONE else View.VISIBLE
        if (now && !hadAccess) openInitial() else if (!jobs.running) refresh()
        hadAccess = now
        updates.checkWhenDue()
        if (now && shared.isNotEmpty()) {
            val uris = shared
            shared = emptyList()
            save(uris, active)
        }
    }

    override fun onPause() {
        super.onPause()
        save()
    }

    // The files are read in onResume, which follows.
    override fun onStart() {
        super.onStart()
        for (panel in listOf(leftPanel, rightPanel)) panel.watch(true)
        sizeMap?.changedMeanwhile()
    }

    override fun onStop() {
        super.onStop()
        for (panel in listOf(leftPanel, rightPanel)) panel.watch(false)
    }

    override val isWorking get() = jobs.isBusy

    private fun save() {
        getPreferences(MODE_PRIVATE).edit()
            .putString("leftPath", leftPanel.lasting)
            .putString("rightPath", rightPanel.lasting)
            .putBoolean("right", active === rightPanel)
            .putInt("sort", leftPanel.settings.sort.ordinal)
            .putBoolean("descending", leftPanel.settings.descending)
            .putInt("sortRight", rightPanel.settings.sort.ordinal)
            .putBoolean("descendingRight", rightPanel.settings.descending)
            .putBoolean("hidden", leftPanel.settings.hidden)
            .apply()
    }

    override fun onDestroy() {
        super.onDestroy()
        windows.remove(this)
        sizeMap?.close()
        Prompts.detach(this)
        jobs.close()
        waiting.close()
    }

    // Layout

    private fun dp(value: Int) = (value * resources.displayMetrics.density).toInt()

    private val bothVisible get() = resources.configuration.screenWidthDp >= Look.WIDE

    private fun buildLayout() {
        for (panel in listOfNotNull(leftPanel, rightPanel, side)) (panel.parent as? LinearLayout)?.removeView(panel)
        if (!bothVisible) closeSide()
        isTable = look.isTable(resources.configuration.screenWidthDp, Look.displayWidth(this))
        leftPanel.setLook(isTable, look)
        rightPanel.setLook(isTable, look)
        val root = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        topMenu = if (isTable) TopMenu(this, MENUS, ::menuEntries) else null
        topMenu?.let { root.addView(it, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT)) }
        tabs = LinearLayout(this)
        root.addView(tabs)
        access = accessRequest()
        root.addView(access)
        root.addView(updates.strip())
        val panels = LinearLayout(this).apply {
            addView(leftPanel, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.MATCH_PARENT, 1f))
            addView(rightPanel, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.MATCH_PARENT, 1f).apply { marginStart = if (bothVisible) dp(2) else 0 })
            // On the side of the panel it stands in for.
            side?.let { addView(it, if (active === leftPanel) 2 else 0, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.MATCH_PARENT, 1f)) }
        }
        root.addView(panels, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, 0, 1f))
        if (!isTable) root.addView(functionBar()) else if (look.buttons) root.addView(keyBar())
        keepInside(root)
        setContentView(root)
        access.visibility = if (hasAccess()) View.GONE else View.VISIBLE
        showActive()
    }

    override fun onConfigurationChanged(configuration: Configuration) {
        super.onConfigurationChanged(configuration)
        buildLayout()
    }

    private fun functionBar(): View {
        val bar = LinearLayout(this).apply { setPadding(dp(4), 0, dp(4), 0) }
        val buttons = mutableListOf<Button>()
        fun add(label: String, action: (View) -> Unit) {
            val button = Button(this, null, android.R.attr.borderlessButtonStyle).apply {
                text = label
                isAllCaps = false
                isSingleLine = true
                minWidth = 0
                minimumWidth = 0
                setPadding(dp(4), 0, dp(4), 0)
                setTextColor(getColor(R.color.accent))
                setOnClickListener(action)
            }
            buttons.add(button)
            // Each label gets the width it needs and an equal share of the rest.
            bar.addView(button, LinearLayout.LayoutParams(LinearLayout.LayoutParams.WRAP_CONTENT, dp(52), 1f))
        }
        add("Kopírovat") { copyOrMove(false) }
        add("Přesunout") { copyOrMove(true) }
        add("Smazat") { delete() }
        add("Složka") { create(true) }
        add("Více") { showMenu(it) }
        more = buttons.last()
        // Large system fonts do not fit on a narrow screen; the labels then shrink together.
        val available = dp(resources.configuration.screenWidthDp - 8 - buttons.size * 8 - 2)
        val needed = buttons.sumOf { it.paint.measureText(it.text.toString()).toDouble() }
        if (needed > available) {
            val size = (buttons[0].textSize * available / needed).toFloat()
            buttons.forEach { it.setTextSize(TypedValue.COMPLEX_UNIT_PX, size) }
        }
        return bar
    }

    /** The function keys for those who have no keyboard or do not remember them. */
    private fun keyBar(): View {
        val keys = listOf(
            Triple("F2", "Přejmenovat", Command.RENAME),
            Triple("F3", "Zobrazit", Command.VIEW),
            Triple("F4", "Upravit", Command.EDIT),
            Triple("F5", "Kopírovat", Command.COPY),
            Triple("F6", "Přesunout", Command.MOVE),
            Triple("F7", "Složka", Command.NEW_FOLDER),
            Triple("F8", "Smazat", Command.DELETE),
            Triple("Alt+F7", "Hledat", Command.FIND),
        )
        val bar = LinearLayout(this)
        val buttons = keys.map { (key, label, command) ->
            TextView(this).apply {
                text = SpannableString("$key $label").apply { setSpan(StyleSpan(Typeface.BOLD), 0, key.length, 0) }
                textSize = 13f
                gravity = Gravity.CENTER
                isSingleLine = true
                setTextColor(getColor(R.color.text))
                setBackgroundResource(selectable())
                setOnClickListener { run(command) }
                bar.addView(this, LinearLayout.LayoutParams(LinearLayout.LayoutParams.WRAP_CONTENT, dp(44), 1f))
            }
        }
        val available = dp(resources.configuration.screenWidthDp - 8 * buttons.size)
        fun needed() = buttons.sumOf { it.paint.measureText(it.text.toString()).toDouble() }
        // A narrow window has space only for the names, or for smaller ones.
        if (needed() > available) buttons.forEachIndexed { at, button -> button.text = keys[at].second }
        val rest = needed()
        if (rest > available) buttons.forEach { it.setTextSize(TypedValue.COMPLEX_UNIT_PX, (it.textSize * available / rest).toFloat()) }
        return bar
    }

    private fun changeLook(changed: Look) {
        changed.save(getSharedPreferences("look", MODE_PRIVATE))
        for (window in windows) {
            window.look = changed
            window.buildLayout()
        }
    }

    private fun chooseFontSize() {
        val sizes = Look.FONT_SIZES.toList()
        AlertDialog.Builder(this)
            .setTitle("Velikost písma v panelech")
            .setSingleChoiceItems(sizes.map { it.toString() }.toTypedArray(), sizes.indexOf(look.fontSize)) { dialog, which ->
                dialog.dismiss()
                changeLook(look.copy(fontSize = sizes[which]))
            }
            .setNegativeButton("Zrušit", null)
            .show()
    }

    private fun showActive() {
        leftPanel.setActive(active === leftPanel)
        rightPanel.setActive(active === rightPanel)
        val both = bothVisible && side == null
        leftPanel.visibility = if (both || active === leftPanel) View.VISIBLE else View.GONE
        rightPanel.visibility = if (both || active === rightPanel) View.VISIBLE else View.GONE
        tabs.removeAllViews()
        tabs.visibility = if (bothVisible) View.GONE else View.VISIBLE
        for (panel in listOf(leftPanel, rightPanel)) {
            val selected = panel === active
            val tab = TextView(this).apply {
                val count = if (panel.marked.isEmpty()) "" else " (${panel.marked.size})"
                text = (if (panel.lasting == storage) "Úložiště" else nameOf(panel.lasting)) + count
                contentDescription = (if (panel === leftPanel) "Levý panel: " else "Pravý panel: ") + text
                gravity = Gravity.CENTER
                isSingleLine = true
                ellipsize = TextUtils.TruncateAt.MIDDLE
                setPadding(dp(8), dp(12), dp(8), dp(12))
                setTypeface(typeface, if (selected) Typeface.BOLD else Typeface.NORMAL)
                setTextColor(getColor(if (selected) R.color.accent else R.color.secondary))
                setBackgroundColor(getColor(if (selected) R.color.active else R.color.bar))
                isSelected = selected
                setOnClickListener { onActivated(panel) }
            }
            tabs.addView(tab, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        }
    }

    private var touchX = 0f
    private var touchY = 0f
    private var touchTime = 0L

    /** A quick horizontal swipe switches the panels when only one is visible. */
    override fun dispatchTouchEvent(event: MotionEvent): Boolean {
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                touchX = event.x
                touchY = event.y
                touchTime = event.eventTime
            }
            MotionEvent.ACTION_UP -> {
                val (dx, dy) = event.x - touchX to event.y - touchY
                if (!bothVisible && event.eventTime - touchTime < 500 && abs(dx) > dp(80) && abs(dx) > 3 * abs(dy)) {
                    val target = if (dx < 0) rightPanel else leftPanel
                    if (target !== active) {
                        event.action = MotionEvent.ACTION_CANCEL
                        super.dispatchTouchEvent(event)
                        onActivated(target)
                        return true
                    }
                }
            }
        }
        return super.dispatchTouchEvent(event)
    }

    // Panels

    override fun onActivated(panel: PanelView) {
        if (active === panel) return
        active = panel
        showActive()
        followSizes()
    }

    override fun onChanged(panel: PanelView) {
        showActive()
        save()
        if (panel === active) followSizes()
    }

    override fun onOpen(panel: PanelView, entry: Entry) {
        when {
            entry.isDirectory || entry.isArchive -> panel.open(entry.path)
            preview != null -> preview?.show(entry, panel.inArchive)
            else -> withRealFile(panel, entry) { openFile(it) }
        }
    }

    private val showCurrent = Runnable { active.current?.let { preview?.show(it, active.inArchive) } }

    override fun onCursorMoved(panel: PanelView) {
        if (panel === active) followSizes()
        if (preview == null || panel !== active) return
        // Not every file that a held key passes.
        leftPanel.removeCallbacks(showCurrent)
        leftPanel.postDelayed(showCurrent, 150)
    }

    override fun onFilesChanged(panel: PanelView, since: Long) {
        sizeMap?.changed(panel.path, since)
    }

    // Mouse

    override fun onContextMenu(panel: PanelView, x: Float, y: Float) {
        panel.showContextMenu(x, y)
    }

    override fun onCreateContextMenu(menu: ContextMenu, view: View, info: ContextMenu.ContextMenuInfo?) {
        super.onCreateContextMenu(menu, view, info)
        fillMenu(menu, true)
    }

    override fun onDrag(panel: PanelView) {
        val entries = panel.selection().ifEmpty { return }
        // Other applications can get only files; our windows know the paths.
        val isPlain = !isRemote(panel.path) && !panel.inArchive && entries.none { it.isDirectory }
        val clip = if (isPlain) {
            clipOf(entries.map { SharedFiles.uri(packageName, it.path) })
        } else {
            ClipData.newPlainText(null, entries.joinToString("\n") { it.name })
        }
        val label = TextView(this).apply {
            text = if (entries.size == 1) entries[0].name else "Položky: ${entries.size}"
            setPadding(dp(12), dp(8), dp(12), dp(8))
            setTextColor(getColor(R.color.text))
            setBackgroundColor(getColor(R.color.active))
            maxWidth = dp(280)
            isSingleLine = true
            ellipsize = TextUtils.TruncateAt.MIDDLE
            measure(View.MeasureSpec.UNSPECIFIED, View.MeasureSpec.UNSPECIFIED)
            layout(0, 0, measuredWidth, measuredHeight)
        }
        dragged = Dragged(panel, entries, panel.inArchive)
        val flags = View.DRAG_FLAG_GLOBAL or View.DRAG_FLAG_GLOBAL_URI_READ
        val started = try {
            panel.startDragAndDrop(clip, View.DragShadowBuilder(label), null, flags)
        } catch (_: RuntimeException) {
            // Too many files for one message to the system.
            false
        }
        if (!started) {
            dragged = null
            toast("Tolik souborů přetáhnout nejde, použijte Kopírovat.")
        }
    }

    private fun onDragEvent(panel: PanelView, event: DragEvent): Boolean {
        when (event.action) {
            DragEvent.ACTION_DRAG_ENDED -> dragged = null
            DragEvent.ACTION_DROP -> {
                val own = dragged
                if (own?.panel === panel) return false
                if (own != null) {
                    onActivated(panel)
                    drop(own, panel.path)
                    return true
                }
                val clip = event.clipData ?: return false
                val uris = (0 until clip.itemCount).mapNotNull { clip.getItemAt(it).uri }
                if (uris.isEmpty()) return false
                requestDragAndDropPermissions(event)
                onActivated(panel)
                save(uris, panel)
            }
        }
        return true
    }

    private fun drop(files: Dragged, target: String) {
        val paths = files.entries.map { it.path }
        AlertDialog.Builder(this)
            .setTitle("Přenést ${title(files.entries)}?")
            .setMessage("Do složky $target")
            .setPositiveButton("Kopírovat") { _, _ -> runJob("Kopírování", "copy", paths, target) }
            .apply { if (!files.inArchive) setNeutralButton("Přesunout") { _, _ -> runJob("Přesouvání", "move", paths, target) } }
            .setNegativeButton("Zrušit", null)
            .show()
    }

    /** Saves files from another application to the directory of a panel. */
    private fun save(uris: List<Uri>, panel: PanelView) {
        if (panel.inArchive) return toast("Do archivu ukládat nejde, otevřete jinou složku a zkuste to znovu.")
        ask(if (uris.size == 1) "Uložit soubor do" else "Uložit soubory (${uris.size}) do", panel.lasting, "Uložit") { target ->
            val cancelled = AtomicBoolean()
            val temporary = File(received, System.nanoTime().toString())
            jobs.start("Ukládání", { callback ->
                try {
                    val paths = Received.save(this, uris, temporary, cancelled, callback)
                    // The core forgets an earlier cancelling when it begins.
                    if (cancelled.get()) "1" else Core.run("move", paths.toTypedArray(), target, "", callback)
                } catch (error: IOException) {
                    "0\u0000${error.message}"
                } catch (error: SecurityException) {
                    "0\u0000Aplikace k souboru nedala přístup."
                } finally {
                    temporary.deleteRecursively()
                }
            }, {
                cancelled.set(true)
                Core.cancel()
            }) { showResult(it) }
        }
    }

    // Keyboard

    private val handledKeys = HashSet<Int>()

    /** Dialogs and menus are windows of their own, so their keys do not come here. */
    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (event.action == KeyEvent.ACTION_UP && handledKeys.remove(event.keyCode)) return true
        if (event.action != KeyEvent.ACTION_DOWN || event.isMetaPressed || !hadAccess || !handleKey(event)) return super.dispatchKeyEvent(event)
        handledKeys.add(event.keyCode)
        return true
    }

    private fun handleKey(event: KeyEvent): Boolean {
        val panel = active
        hotFolderOf(event)?.let { number ->
            if (event.repeatCount == 0) if (event.isShiftPressed) saveHotFolder(number) else openHotFolder(number)
            return true
        }
        if (panel.typed.isNotEmpty()) {
            when (event.keyCode) {
                KeyEvent.KEYCODE_ESCAPE -> panel.type("")
                KeyEvent.KEYCODE_DEL -> panel.type(panel.typed.dropLast(1))
                KeyEvent.KEYCODE_DPAD_UP -> panel.nextTyped(-1)
                KeyEvent.KEYCODE_DPAD_DOWN -> panel.nextTyped(1)
                else -> null
            }?.let { return true }
        }
        val isOperator = event.keyCode in listOf(KeyEvent.KEYCODE_NUMPAD_ADD, KeyEvent.KEYCODE_NUMPAD_SUBTRACT, KeyEvent.KEYCODE_NUMPAD_MULTIPLY)
        val typed = typedCharacter(event).takeIf { !isOperator }
        if (typed != null && (typed != ' ' || panel.typed.isNotEmpty())) {
            panel.type(panel.typed + typed)
            return true
        }
        val command = commandOf(event.keyCode, event.isCtrlPressed, event.isShiftPressed, event.isAltPressed) ?: return false
        if (panel.typed.isNotEmpty()) panel.type("")
        // Holding a key moves the cursor but does not repeat operations.
        if (event.repeatCount == 0 || command in REPEATED) run(command)
        return true
    }

    private fun run(command: Command) {
        val panel = active
        when (command) {
            Command.SWITCH_PANEL -> {
                onActivated(other)
                active.showCursor()
            }
            Command.SWAP_PANELS -> {
                val path = panel.path
                panel.open(other.path)
                other.open(path)
            }
            Command.UP -> panel.goUp()
            Command.OPEN -> if (!panel.hasCursor) panel.showCursor() else panel.current?.let { onOpen(panel, it) } ?: panel.goUp()
            Command.OPEN_WITH -> openWith()
            Command.IN_LEFT, Command.IN_RIGHT -> {
                val target = panel.current?.takeIf { it.isDirectory || it.isArchive }?.path ?: panel.path
                (if (command == Command.IN_LEFT) leftPanel else rightPanel).open(target)
            }
            Command.BACK -> panel.step(-1)
            Command.FORWARD -> panel.step(1)
            Command.HOME -> panel.open(storage)
            Command.PLACES_LEFT, Command.PLACES_RIGHT -> {
                onActivated(if (command == Command.PLACES_LEFT) leftPanel else rightPanel)
                onPathClicked(active)
            }
            Command.PATH -> askPath(panel)
            Command.CURSOR_UP -> panel.moveBy(-1)
            Command.CURSOR_DOWN -> panel.moveBy(1)
            Command.PAGE_UP -> panel.moveBy(-panel.pageRows)
            Command.PAGE_DOWN -> panel.moveBy(panel.pageRows)
            Command.FIRST -> panel.moveTo(0)
            Command.LAST -> panel.moveTo(Int.MAX_VALUE)
            Command.MARK, Command.MARK_DOWN -> panel.markAndMove(1)
            Command.MARK_UP -> panel.markAndMove(-1)
            Command.MARK_ALL -> panel.markAll()
            Command.CLEAR_MARKS -> panel.clearMarks()
            Command.INVERT -> panel.invertMarks()
            Command.MARK_GROUP -> markMatching(true)
            Command.UNMARK_GROUP -> markMatching(false)
            Command.COMPARE -> compare()
            Command.RENAME -> rename()
            Command.VIEW -> viewSelected()
            Command.EDIT -> edit()
            Command.NEW_FILE -> create(false)
            Command.COPY -> copyOrMove(false)
            Command.MOVE -> copyOrMove(true)
            Command.NEW_FOLDER -> create(true)
            Command.DELETE -> delete()
            Command.DELETE_FOR_GOOD -> delete(true)
            Command.PROPERTIES -> properties()
            Command.ATTRIBUTES -> attributes()
            Command.CLIP_COPY -> toClipboard(false)
            Command.CLIP_CUT -> toClipboard(true)
            Command.CLIP_PASTE -> paste()
            Command.COPY_PATH -> copyPath()
            Command.PACK -> pack()
            Command.UNPACK -> unpack()
            Command.FIND -> find()
            Command.HIDDEN -> toggleHidden()
            Command.REFRESH -> {
                refresh(false)
                sizeMap?.rescan()
            }
            Command.SORT_NAME -> sortBy(SortBy.NAME)
            Command.SORT_EXTENSION -> sortBy(SortBy.EXTENSION)
            Command.SORT_DATE -> sortBy(SortBy.DATE)
            Command.SORT_SIZE -> sortBy(SortBy.SIZE)
            Command.PREVIEW -> if (bothVisible) togglePreview() else previewSelected()
            Command.SIZE_MAP -> toggleSizeMap()
            Command.SHARE -> share()
            Command.NEW_WINDOW -> newWindow()
            Command.SERVERS -> servers.show()
            Command.ACCOUNTS -> cloud.show()
            Command.MENU -> topMenu?.open(0) ?: showMenu(more)
            Command.HELP -> showText("Klávesy a myš", SHORTCUTS)
            Command.EXIT -> finish()
            Command.NOTHING -> {}
        }
    }

    private fun openHotFolder(number: Int) {
        val path = hotFolders[number] ?: return toast("Rychlá složka $number není nastavená. Uložíte ji klávesami Ctrl+Shift+$number.")
        active.open(path)
    }

    private fun saveHotFolder(number: Int) {
        hotFolders[number] = active.path
        toast("Rychlá složka $number: ${placeName(active.path)}")
    }

    override fun onSort(panel: PanelView, sort: SortBy) {
        onActivated(panel)
        sortBy(sort)
    }

    private fun sortBy(sort: SortBy) = order(sort, active.settings.sort == sort && !active.settings.descending)

    /** The headings of the table belong to one panel, elsewhere both have the same order. */
    private fun order(sort: SortBy, descending: Boolean) {
        for (panel in if (isTable) listOf(active) else listOf(leftPanel, rightPanel)) {
            panel.settings.sort = sort
            panel.settings.descending = descending
            panel.sort()
        }
    }

    private fun toggleHidden() {
        val hidden = !active.settings.hidden
        for (panel in listOf(leftPanel, rightPanel)) panel.settings.hidden = hidden
        refresh()
    }

    private fun toClipboard(cut: Boolean) {
        val entries = selection() ?: return
        if (cut && active.inArchive) return toast("Z archivu lze soubory jen kopírovat.")
        FileClipboard.put(entries.map { it.path }, cut)
        toast("${if (cut) "K přesunutí" else "Ke zkopírování"}: ${title(entries)}. Vložíte je v cílové složce.")
    }

    private fun paste() {
        val (paths, cut) = FileClipboard.paths to FileClipboard.cut
        if (paths.isEmpty()) return toast("Není co vložit.")
        if (jobs.isBusy) return toast("Předchozí operace ještě běží.")
        if (cut) FileClipboard.put(emptyList(), false)
        runJob(if (cut) "Přesouvání" else "Kopírování", if (cut) "move" else "copy", paths, active.path)
    }

    private fun copyPath() {
        val paths = active.selection().map { it.path }.ifEmpty { listOf(active.path) }
        getSystemService(ClipboardManager::class.java)?.setPrimaryClip(ClipData.newPlainText(null, paths.joinToString("\n")))
        toast("Cesta je zkopírovaná.")
    }

    private fun newWindow() = startActivity(
        Intent(this, WindowActivity::class.java)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_DOCUMENT or Intent.FLAG_ACTIVITY_MULTIPLE_TASK or Intent.FLAG_ACTIVITY_LAUNCH_ADJACENT)
            .putExtra("leftPath", leftPanel.lasting)
            .putExtra("rightPath", rightPanel.lasting),
    )

    @Deprecated("Deprecated in Java")
    override fun onBackPressed() {
        when {
            active.typed.isNotEmpty() -> active.type("")
            active.cancelOpening() -> {}
            side != null -> {
                closeSide()
                buildLayout()
            }
            active.marked.isNotEmpty() -> active.clearMarks()
            active.path != storage && active.goUp() -> {}
            isRemote(active.path) -> active.open(storage)
            else -> {
                @Suppress("DEPRECATION")
                super.onBackPressed()
            }
        }
    }

    private fun refresh(quiet: Boolean = true) {
        leftPanel.refresh(quiet)
        rightPanel.refresh(quiet)
    }

    /** The list opens at once; what has to be asked of the storage is put right later. */
    override fun onPathClicked(panel: PanelView) {
        val places = mutableListOf("Interní úložiště" to storage)
        if (Build.VERSION.SDK_INT >= 30) {
            for (volume in getSystemService(StorageManager::class.java).storageVolumes) {
                val directory = volume.directory?.path ?: continue
                if (!volume.isPrimary) places.add(volume.getDescription(this) to directory)
            }
        }
        val folders = listOf(
            "Stažené" to Environment.DIRECTORY_DOWNLOADS,
            "Dokumenty" to Environment.DIRECTORY_DOCUMENTS,
            "Fotoaparát" to Environment.DIRECTORY_DCIM,
            "Obrázky" to Environment.DIRECTORY_PICTURES,
            "Hudba" to Environment.DIRECTORY_MUSIC,
        ).map { (label, directory) -> label to join(storage, directory) }
        val storages = places.toList()
        places.addAll(folders)
        hotFolders.all.forEach { (number, path) -> places.add("★ ${placeName(path)}  ($number)" to path) }
        val accounts = CloudAccount.all()
        accounts.forEach { places.add(it.label to it.root) }
        val known = RemoteServer.all()
        known.forEach { places.add(it.label to it.root) }
        places.add("Cloudové účty…" to MANAGE_ACCOUNTS)
        places.add("Servery a síťové disky…" to MANAGE_SERVERS)
        if (panel.history.others.isNotEmpty()) places.add("Historie…" to HISTORY)
        places.add("Zadat cestu…" to "")

        val adapter = object : ArrayAdapter<Pair<String, String>>(this, android.R.layout.simple_list_item_1, places) {
            override fun getView(position: Int, recycled: View?, parent: ViewGroup) =
                super.getView(position, recycled, parent).also { (it as TextView).text = places[position].first }
        }
        val row = WaitingRow(this, "Přejít jinam můžete hned.").apply {
            text = "Zjišťuji stav úložišť…"
            setPadding(dp(24), dp(8), dp(24), dp(8))
            visibility = View.GONE
        }
        val dialog = AlertDialog.Builder(this)
            .setTitle("Přejít")
            .setAdapter(adapter) { _, which ->
                val (_, path) = places[which]
                val account = accounts.firstOrNull { it.root == path }
                val server = known.firstOrNull { it.root == path }
                if (account != null) {
                    cloud.enter(account)
                } else if (server != null) {
                    servers.enter(server)
                } else if (path == HISTORY) {
                    showHistory(panel)
                } else if (path == MANAGE_ACCOUNTS) {
                    cloud.show()
                } else if (path == MANAGE_SERVERS) {
                    servers.show()
                } else if (path.isNotEmpty()) {
                    panel.open(path)
                } else {
                    askPath(panel)
                }
            }
            .setView(row)
            .show()
        val notice = Runnable { row.visibility = View.VISIBLE }
        row.postDelayed(notice, NOTICE_DELAY)
        thread(name = "places") {
            val missing = folders.filter { !File(it.second).isDirectory }
            val cards = if (Build.VERSION.SDK_INT >= 30) {
                emptyList()
            } else {
                getExternalFilesDirs(null).filterNotNull().drop(1).map { directory ->
                    val root = directory.path.substringBefore("/Android/")
                    "Karta ${nameOf(root)}" to root
                }
            }
            val trashes = (storages + cards).filter { !File(Trash.of(it.second)).list().isNullOrEmpty() }.map { (label, root) ->
                (if (root == storage) "Koš" else "Koš: $label") to Trash.of(root)
            }
            runOnUiThread {
                row.removeCallbacks(notice)
                if (isDestroyed || !dialog.isShowing) return@runOnUiThread
                row.visibility = View.GONE
                places.removeAll(missing.toSet())
                places.addAll(1, cards)
                places.addAll(storages.size + cards.size + folders.size - missing.size, trashes)
                adapter.notifyDataSetChanged()
            }
        }
    }

    private fun askPath(panel: PanelView) = ask("Zadat cestu", panel.path, "Přejít") { panel.open(it.trimEnd('/').ifEmpty { "/" }) }

    private fun showHistory(panel: PanelView) {
        val visited = panel.history.others
        AlertDialog.Builder(this)
            .setTitle("Historie")
            .setItems(visited.toTypedArray()) { _, which -> panel.open(visited[which]) }
            .setNegativeButton("Zavřít", null)
            .show()
    }

    private fun toggleHotFolder() {
        val path = active.path
        val number = hotFolders.numberOf(path)
        if (number != null) {
            hotFolders[number] = null
            return toast("Složka už není mezi rychlými.")
        }
        val added = hotFolders.add(path) ?: return toast("Všech deset rychlých složek je obsazených. Některou nejdřív odeberte.")
        toast("Rychlá složka $added: ${placeName(path)}. Najdete ji po klepnutí na cestu.")
    }

    // Dialogs

    private fun toast(text: String) = Toast.makeText(this, text, Toast.LENGTH_LONG).show()

    private fun showText(title: String, text: String) {
        AlertDialog.Builder(this).setTitle(title).setMessage(text).setPositiveButton("Zavřít", null).show()
    }

    private fun input(text: String) = EditText(this).apply {
        setText(text)
        isSingleLine = true
        inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
    }

    private fun form(vararg views: View) = LinearLayout(this).apply {
        orientation = LinearLayout.VERTICAL
        setPadding(dp(20), dp(8), dp(20), 0)
        views.forEach { addView(it) }
    }

    /** Asks for one line of text; `extra` is added below it. */
    private fun ask(title: String, initial: String, button: String, extra: View? = null, selectName: Boolean = false, action: (String) -> Unit) {
        val field = input(initial)
        val dialog = AlertDialog.Builder(this)
            .setTitle(title)
            .setView(if (extra == null) form(field) else form(field, extra))
            .setPositiveButton(button) { _, _ -> field.text.toString().trim().takeIf { it.isNotEmpty() }?.let(action) }
            .setNegativeButton("Zrušit", null)
            .create()
        dialog.window?.setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_STATE_VISIBLE)
        dialog.show()
        field.setOnEditorActionListener { _, _, _ -> dialog.getButton(AlertDialog.BUTTON_POSITIVE).performClick() }
        field.requestFocus()
        val dot = initial.lastIndexOf('.')
        if (selectName && dot > 0) field.setSelection(0, dot) else field.selectAll()
    }

    /** The marked entries; explains how to mark some when there are none. */
    private fun selection(): List<Entry>? {
        val entries = active.selection()
        if (entries.isEmpty()) toast(
            if (isTable) "Nejdřív klepněte na soubor. Podržením prstu jich označíte víc." else "Nejdřív označte soubory: podržte prst na řádku nebo klepněte na ikonu.",
        )
        return entries.ifEmpty { null }
    }

    private fun title(entries: List<Entry>) = if (entries.size == 1) "„${entries[0].name}“" else "položky (${entries.size})"

    private fun validName(name: String): Boolean {
        val valid = '/' !in name && name != "." && name != ".."
        if (!valid) toast("Jméno nesmí obsahovat lomítko.")
        return valid
    }

    // Operations

    private fun runJob(title: String, job: String, entries: List<Entry>, target: String, option: String = "") =
        runJob(title, job, entries.map { it.path }, target, option)

    @JvmName("runJobWithPaths")
    private fun runJob(title: String, job: String, paths: List<String>, target: String, option: String = "") {
        val sources = paths.toTypedArray()
        jobs.start(title, { Core.run(job, sources, target, option, it) }) { showResult(it) }
    }

    private fun showResult(answer: List<String>) {
        val errors = answer.drop(1)
        when {
            errors.isNotEmpty() -> {
                val shown = errors.take(50).joinToString("\n\n")
                val rest = if (errors.size > 50) "\n\n… a dalších ${errors.size - 50}" else ""
                showText(if (answer[0] == "1") "Zrušeno, s chybami" else "Hotovo s chybami", shown + rest)
            }
            answer[0] == "1" -> toast("Zrušeno")
            else -> active.clearMarks()
        }
        windows.forEach {
            it.refresh()
            it.sizeMap?.rescan()
        }
    }

    private fun copyOrMove(move: Boolean) {
        val entries = selection() ?: return
        val overwrite = CheckBox(this).apply { text = "Přepsat existující soubory" }
        // Unpacking cannot ask about each file.
        val extra = if (active.inArchive) overwrite else null
        val verb = if (move) "Přesunout" else "Kopírovat"
        ask("$verb ${title(entries)} do", other.path, verb, extra) { target ->
            runJob(if (move) "Přesouvání" else "Kopírování", if (move) "move" else "copy", entries, target, if (overwrite.isChecked) "overwrite" else "")
        }
    }

    private fun delete(permanently: Boolean = false) {
        val entries = selection() ?: return
        val hasTrash = !isRemote(active.path) && !active.inArchive && !Trash.contains(active.path)
        val forGood = CheckBox(this).apply {
            text = "Smazat natrvalo"
            isChecked = permanently
        }
        AlertDialog.Builder(this)
            .setTitle("Smazat ${title(entries)}?")
            .setMessage(
                when {
                    isServer(active.path) -> "Server nemá koš, soubory budou smazány natrvalo."
                    isRemote(active.path) -> "Přesunou se do koše cloudové služby."
                    hasTrash -> "Přesunou se do koše, odkud je lze vrátit."
                    else -> "Soubory budou smazány natrvalo."
                },
            )
            .apply { if (hasTrash) setView(form(forGood)) }
            .setPositiveButton("Smazat") { _, _ ->
                runJob("Mazání", if (hasTrash && !forGood.isChecked) "trash" else "delete", entries, "")
            }
            .setNegativeButton("Zrušit", null)
            .show()
    }

    private fun emptyTrash(root: String) {
        AlertDialog.Builder(this)
            .setTitle("Vysypat koš?")
            .setMessage("Všechno v koši bude smazáno natrvalo.")
            .setPositiveButton("Vysypat") { _, _ ->
                for (panel in listOf(leftPanel, rightPanel)) if (Trash.contains(panel.lasting) && Trash.storageOf(panel.lasting) == root) panel.open(root)
                runJob("Vysypávání koše", "empty", listOf(root), "")
            }
            .setNegativeButton("Zrušit", null)
            .show()
    }

    /** The user may have gone elsewhere before a slow change was finished. */
    private fun showChanged(panel: PanelView, directory: String, name: String) {
        if (panel.lasting != directory || panel.isOpening) {
            panel.refresh()
        } else {
            panel.clearMarks()
            panel.open(directory, name)
        }
        // After the panel, which would otherwise ask for the same once more.
        sizeMap?.rescan()
    }

    private fun create(directory: Boolean) {
        val panel = active
        ask(if (directory) "Nová složka" else "Nový soubor", "", "Vytvořit") { name ->
            if (!validName(name)) return@ask
            val parent = panel.path
            waiting.run("Vytvářím $name…", false, { Core.create(join(parent, name), directory) }) { error ->
                if (error.isEmpty()) showChanged(panel, parent, name) else toast("$name: $error")
            }
        }
    }

    private fun rename() {
        val panel = active
        val entry = selection()?.singleOrNull() ?: return toast("Přejmenovat lze jeden označený soubor.")
        ask("Přejmenovat", entry.name, "Přejmenovat", selectName = !entry.isDirectory) { name ->
            if (!validName(name)) return@ask
            val parent = panel.path
            waiting.run("Přejmenovávám ${entry.name}…", false, { Core.rename(entry.path, join(parent, name)) }) { error ->
                if (error.isEmpty()) showChanged(panel, parent, name) else toast("$name: $error")
            }
        }
    }

    /** Where archives are made and unpacked: the other panel unless it shows a remote drive. */
    private val archiveTarget get() = if (isRemote(other.path)) active.path else other.path

    private fun pack() {
        val entries = selection() ?: return
        if (isRemote(active.path)) return toast("Soubory ze vzdáleného úložiště nejdřív stáhněte.")
        val base = if (entries.size == 1) entries[0].name.substringBeforeLast('.').ifEmpty { entries[0].name } else nameOf(active.path)
        val hint = TextView(this).apply { text = "Typ určuje přípona: .zip, .7z, .tar, .tar.gz, .tar.xz, .tar.zst nebo .tar.bz2" }
        ask("Zabalit ${title(entries)}", join(archiveTarget, "$base.zip"), "Zabalit", hint) { target ->
            runJob("Balení", "pack", entries, target)
        }
    }

    private fun unpack() {
        val entries = selection()?.filter { it.isArchive }?.ifEmpty { null } ?: return toast("Označte archivy, které chcete rozbalit.")
        val overwrite = CheckBox(this).apply { text = "Přepsat existující soubory" }
        ask("Rozbalit ${title(entries)} do", archiveTarget, "Rozbalit", overwrite) { target ->
            runJob("Rozbalování", "unpack", entries, target, if (overwrite.isChecked) "overwrite" else "")
        }
    }

    private fun properties() {
        val entries = selection() ?: return
        val lines = mutableListOf<String>()
        val single = entries.singleOrNull()
        if (single != null) {
            lines.add("Umístění: ${parentOf(single.path)}")
            if (single.link.isNotEmpty()) lines.add("Odkaz na: ${single.link}")
            single.modified?.let { lines.add("Změněno: ${java.text.DateFormat.getDateTimeInstance().format(Date(it * 1000))}") }
            if (single.permissions.isNotEmpty()) lines.add("Oprávnění: ${single.permissions}")
        }
        if (active.inArchive) {
            lines.add("Velikost: ${Formatter.formatFileSize(this, entries.filter { !it.isDirectory }.sumOf { it.size })}")
            showText(if (single != null) single.name else title(entries), lines.joinToString("\n"))
            return
        }
        val sources = entries.map { it.path }.toTypedArray()
        jobs.start("Zjišťuji velikost", { Core.measure(sources) }) { answer ->
            val numbers = answer.map { it.toLongOrNull() ?: 0 }
            if (numbers.size == 4) {
                lines.add("Velikost: ${Formatter.formatFileSize(this, numbers[2])} (${"%,d".format(numbers[2])} B)")
                if (entries.any { it.isDirectory } || single == null) lines.add("Souborů: ${numbers[0]}, podsložek: ${numbers[1]}")
                if (numbers[3] > 0) lines.add("Nečitelných: ${numbers[3]}")
            }
            if (single == null || single.isDirectory || isRemote(single.path)) {
                showText(if (single != null) single.name else title(entries), lines.joinToString("\n"))
                return@start
            }
            AlertDialog.Builder(this).setTitle(single.name).setMessage(lines.joinToString("\n"))
                .setPositiveButton("Zavřít", null)
                .setNeutralButton("Kontrolní součty") { _, _ -> checksums(File(single.path)) }
                .show()
        }
    }

    private fun checksums(file: File) {
        val cancelled = AtomicBoolean()
        val compute = { callback: Core.Callback ->
            try {
                val total = file.length()
                var shown = 0L
                val sums = file.inputStream().use { input ->
                    Checksums.compute(input) { done ->
                        val now = System.currentTimeMillis()
                        if (now - shown >= 100) {
                            shown = now
                            callback.progress(file.path, "", done, total)
                        }
                        !cancelled.get()
                    }
                }
                (listOf("") + sums.orEmpty()).joinToString("\u0000")
            } catch (error: IOException) {
                error.message ?: "Soubor nelze přečíst."
            }
        }
        jobs.start("Kontrolní součty", compute, { cancelled.set(true) }) { answer ->
            if (answer[0].isNotEmpty()) return@start showText(file.name, answer[0])
            val sums = answer.drop(1).ifEmpty { return@start }
            val text = TextView(this).apply {
                text = Checksums.KINDS.zip(sums).joinToString("\n\n") { (kind, sum) -> "$kind\n$sum" }
                typeface = Typeface.MONOSPACE
                textSize = 12f
                setTextIsSelectable(true)
            }
            val verdict = TextView(this)
            val typed = input("").apply { hint = "Porovnat se součtem z webu" }
            typed.addTextChangedListener(object : TextWatcher {
                override fun beforeTextChanged(text: CharSequence?, start: Int, count: Int, after: Int) {}
                override fun onTextChanged(text: CharSequence?, start: Int, before: Int, count: Int) {}
                override fun afterTextChanged(text: Editable?) {
                    verdict.text = Checksums.verdict(text.toString(), sums)
                }
            })
            AlertDialog.Builder(this).setTitle(file.name)
                .setView(ScrollView(this).apply { addView(form(text, typed, verdict)) })
                .setPositiveButton("Zavřít", null)
                .show()
        }
    }

    /** The time of the last change and, on servers with SFTP, the permissions. */
    private fun attributes() {
        val entries = selection() ?: return
        if (active.inArchive) return toast("V archivu atributy měnit nejde.")
        val format = SimpleDateFormat("d. M. yyyy H:mm:ss", Locale.ROOT).apply { isLenient = false }
        val changeTime = CheckBox(this).apply { text = "Změnit čas poslední změny" }
        val time = input(format.format(entries[0].modified?.let { Date(it * 1000) } ?: Date())).apply { hint = "den. měsíc. rok hodina:minuta:sekunda" }
        val changeMode = CheckBox(this).apply { text = "Změnit přístupová práva" }
        val mode = input(octalOf(entries[0].permissions) ?: "644").apply { hint = "Osmičkově, např. 644" }
        val recursive = CheckBox(this).apply { text = "Včetně obsahu složek" }
        val views = mutableListOf<View>(changeTime, time)
        if (active.path.startsWith("sftp://")) views.addAll(listOf(changeMode, mode))
        if (entries.any { it.isDirectory }) views.add(recursive)
        time.addTextChangedListener(ticking(changeTime))
        mode.addTextChangedListener(ticking(changeMode))
        AlertDialog.Builder(this)
            .setTitle("Atributy: ${title(entries)}")
            .setView(form(*views.toTypedArray()))
            .setPositiveButton("Změnit") { _, _ ->
                val seconds = if (!changeTime.isChecked) "" else {
                    val entered = try {
                        format.parse(time.text.toString().trim())
                    } catch (_: ParseException) {
                        null
                    }
                    if (entered == null) return@setPositiveButton toast("Čas zadejte jako 24. 12. 2026 18:30:00.")
                    Math.floorDiv(entered.time, 1000L).toString()
                }
                val octal = if (changeMode.isChecked) mode.text.toString().trim() else ""
                if (changeMode.isChecked && !octal.matches(Regex("[0-7]{3}"))) {
                    return@setPositiveButton toast("Práva zadejte třemi číslicemi od 0 do 7, např. 644.")
                }
                if (seconds.isEmpty() && octal.isEmpty()) return@setPositiveButton
                runJob("Měním atributy", "attributes", entries, "", "$octal;$seconds;${if (recursive.isChecked) 1 else 0}")
            }
            .setNegativeButton("Zrušit", null)
            .show()
    }

    /** Who edits a value wants to change it. */
    private fun ticking(box: CheckBox) = object : TextWatcher {
        override fun beforeTextChanged(text: CharSequence?, start: Int, count: Int, after: Int) {}
        override fun onTextChanged(text: CharSequence?, start: Int, before: Int, count: Int) {}
        override fun afterTextChanged(text: Editable?) {
            box.isChecked = true
        }
    }

    private fun markMatching(on: Boolean) {
        val panel = active
        val hint = TextView(this).apply { text = "Více masek oddělte středníkem, za | napište, co vynechat: *.jpg;*.png|tmp*" }
        ask(if (on) "Označit podle masky" else "Zrušit označení podle masky", "*", if (on) "Označit" else "Zrušit označení", hint) {
            panel.markMatching(it, on)
        }
    }

    /** Marks files that are only in one panel, are newer there or have another size. */
    private fun compare() {
        val (left, right) = leftPanel.files to rightPanel.files
        fun fields(files: List<Entry>) = files.flatMap { listOf(it.name, it.size.toString(), it.modified?.toString().orEmpty()) }.toTypedArray()
        val different = Core.compare(fields(left), fields(right))
        val onLeft = left.filterIndexed { index, _ -> different[index] == '1' }.map { it.path }
        val onRight = right.filterIndexed { index, _ -> different[left.size + index] == '1' }.map { it.path }
        for ((panel, paths) in listOf(leftPanel to onLeft, rightPanel to onRight)) {
            panel.clearMarks()
            panel.mark(paths, true)
        }
        toast(
            if (onLeft.isEmpty() && onRight.isEmpty()) "Složky obsahují stejné soubory." else "Odlišné soubory jsou označené: vlevo ${onLeft.size}, vpravo ${onRight.size}.",
        )
    }

    private fun find() {
        val panel = active
        if (panel.inArchive) return toast("V archivu nelze hledat.")
        val mask = input("*").apply { hint = "Maska jména, např. *.jpg" }
        val content = input("").apply { hint = "Obsahuje text (nepovinné)" }
        AlertDialog.Builder(this)
            .setTitle("Hledat v „${nameOf(panel.path)}“")
            // Reading everything on a remote drive would mean downloading it.
            .setView(if (isRemote(panel.path)) form(mask) else form(mask, content))
            .setPositiveButton("Hledat") { _, _ ->
                val (names, text) = mask.text.toString().ifBlank { "*" } to content.text.toString()
                jobs.start("Hledání", { Core.find(panel.path, names, text, panel.settings.hidden, it) }) { showFound(panel, it) }
            }
            .setNegativeButton("Zrušit", null)
            .show()
    }

    private fun showFound(panel: PanelView, answer: List<String>) {
        val found = (2 until answer.size step 4).filter { it + 3 < answer.size }.map { answer[it] }
        if (found.isEmpty()) return toast(if (answer.size == 2 && answer[1] != "0" && answer[1].toIntOrNull() == null) answer[1] else "Nic nenalezeno")
        val prefix = panel.path.length + 1
        val adapter = ArrayAdapter(this, android.R.layout.simple_list_item_1, found.map { it.drop(prefix) })
        AlertDialog.Builder(this)
            .setTitle("Nalezeno: ${found.size}")
            .setAdapter(adapter) { _, which -> panel.open(parentOf(found[which]) ?: "/", nameOf(found[which])) }
            .setNegativeButton("Zavřít", null)
            .show()
    }

    // Other applications

    /** Unpacks an archive member or downloads a remote file to a temporary file first. */
    private fun withRealFile(panel: PanelView, entry: Entry, before: () -> Unit = {}, action: (String) -> Unit) {
        if (isRemote(entry.path)) {
            if (entry.kind == 'o') {
                return toast("Tuto položku nejde stáhnout" + if (isServer(entry.path)) ", není to soubor." else ", otevřete ji na webu služby.")
            }
            val directory = File(downloads, System.nanoTime().toString())
            val download = { callback: Core.Callback ->
                directory.mkdirs()
                before()
                Core.run("copy", arrayOf(entry.path), directory.path, "", callback)
            }
            jobs.start("Stahování", download) { answer ->
                when {
                    answer.size > 1 -> toast(answer[1])
                    answer[0] == "0" -> action(join(directory.path, entry.name))
                }
            }
            return
        }
        if (!panel.inArchive) return action(entry.path)
        waiting.run("Rozbaluji ${entry.name}…", true, { Core.extractToTemp(entry.path).split('\u0000') }) { answer ->
            if (answer[0].isEmpty()) action(answer[1]) else toast("${entry.name}: ${answer[0]}")
        }
    }

    private fun viewIntent(path: String) = Intent(Intent.ACTION_VIEW)
        .setDataAndType(SharedFiles.uri(packageName, path), SharedFiles.typeOf(path))
        .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)

    private fun openWith() {
        val entry = selection()?.singleOrNull()?.takeIf { !it.isDirectory } ?: return toast("Otevřít v aplikaci lze jeden soubor.")
        withRealFile(active, entry) { startActivity(Intent.createChooser(viewIntent(it), "Otevřít „${entry.name}“")) }
    }

    /** Rights to the files are granted through it. */
    private fun clipOf(uris: List<Uri>) = ClipData.newRawUri(null, uris[0]).apply { uris.drop(1).forEach { addItem(ClipData.Item(it)) } }

    private fun openFile(path: String) {
        try {
            startActivity(viewIntent(path))
        } catch (_: ActivityNotFoundException) {
            viewText(path)
        }
    }

    private fun share() {
        val entries = selection()?.filter { !it.isDirectory }?.ifEmpty { null } ?: return toast("Sdílet lze jen soubory.")
        if (active.inArchive) return toast("Soubory z archivu nejdřív rozbalte.")
        if (isRemote(active.path)) return toast("Soubory ze vzdáleného úložiště nejdřív stáhněte.")
        val uris = ArrayList(entries.map { SharedFiles.uri(packageName, it.path) })
        val types = entries.map { SharedFiles.typeOf(it.path) }.distinct()
        val intent = if (uris.size == 1) {
            Intent(Intent.ACTION_SEND).putExtra(Intent.EXTRA_STREAM, uris[0])
        } else {
            Intent(Intent.ACTION_SEND_MULTIPLE).putParcelableArrayListExtra(Intent.EXTRA_STREAM, uris)
        }
        intent.type = types.singleOrNull() ?: "*/*"
        intent.clipData = clipOf(uris)
        intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        startActivity(Intent.createChooser(intent, "Sdílet ${title(entries)}"))
    }

    private fun viewSelected() {
        val entry = selection()?.singleOrNull()?.takeIf { !it.isDirectory } ?: return toast("Zobrazit lze jeden označený soubor.")
        withRealFile(active, entry) { viewText(it) }
    }

    private fun viewText(path: String, end: Boolean = false) = Viewer(this, waiting, path, nameOf(path), end).open()

    private fun edit() {
        val panel = active
        val entry = selection()?.singleOrNull()?.takeIf { !it.isDirectory } ?: return toast("Upravit lze jeden označený soubor.")
        if (panel.inArchive) return toast("Soubor z archivu nejdřív rozbalte.")
        if (!isRemote(entry.path)) return Editor(this, waiting, jobs, entry.path, entry.path, "") { panel.refresh() }.open()
        if (entry.size > EDIT_LIMIT) return toast("Soubor je pro editor příliš velký, upravit jde nejvýš 1 MiB.")
        var version = ""
        // Asked before the download: a later change then is a difference.
        withRealFile(panel, entry, { version = Editor.versionOf(entry.path) }) { path ->
            Editor(this, waiting, jobs, path, entry.path, version) { panel.refresh() }.open()
        }
    }

    /** Between two panels in place of the other one, otherwise over the whole screen. */
    private fun togglePreview() {
        val new = if (preview == null) PreviewPane(this) else null
        closeSide()
        preview = new
        buildLayout()
        if (new != null) active.current?.let { new.show(it, active.inArchive) }
    }

    /** The caller builds the layout. */
    private fun closeSide() {
        sizeMap?.close()
        for (view in listOfNotNull(side)) (view.parent as? LinearLayout)?.removeView(view)
        sizeMap = null
        preview = null
    }

    private fun toggleSizeMap() {
        if (!bothVisible) return toast("Mapa velikostí potřebuje širší okno.")
        val new = if (sizeMap == null) SizeMapPane(this, this) else null
        closeSide()
        sizeMap = new
        buildLayout()
        followSizes()
    }

    private fun followSizes() {
        val map = sizeMap ?: return
        map.follow(active.path)
        map.select(active.selection().mapTo(HashSet()) { it.name })
    }

    override fun onPicked(name: String): Boolean {
        val isShown = active.select(name)
        // A tap chooses this entry only, as it does on a computer. Otherwise the marked ones would be deleted.
        if (isShown && active.marked.isNotEmpty()) active.clearMarks()
        if (!isShown) toast(if (name.startsWith(".")) "„$name“ patří mezi skryté soubory. Nejdřív je zobrazte klávesami Ctrl+H nebo v nabídce." else "„$name“ v panelu není, obnovte ho.")
        return isShown
    }

    override fun onEnter(path: String, select: String?) = active.open(path, select)

    private fun previewSelected() {
        val panel = active
        val entry = selection()?.singleOrNull()?.takeIf { !it.isDirectory } ?: return toast("Náhled jde ukázat u jednoho označeného souboru.")
        withRealFile(panel, entry) { path -> PreviewWindow(this, path).show() }
    }

    // Menu

    private fun showMenu(anchor: View) {
        val popup = PopupMenu(this, anchor)
        fillMenu(popup.menu, false)
        popup.show()
    }

    /** The menu of the mouse has also what the buttons at the bottom do. */
    private fun fillMenu(root: Menu, ofMouse: Boolean) {
        val chosen = active.selection().isNotEmpty()
        var order = 0
        var menu = root
        fun add(label: String, action: () -> Unit) {
            menu.add(0, order, order++, label).setOnMenuItemClickListener {
                action()
                true
            }
        }
        fun group(label: String, content: () -> Unit) {
            menu = root.addSubMenu(0, order, order++, label)
            content()
            menu = root
        }
        if (ofMouse && chosen) {
            active.current?.let { entry -> add("Otevřít") { onOpen(active, entry) } }
            add("Kopírovat do…") { copyOrMove(false) }
            add("Přesunout do…") { copyOrMove(true) }
            add("Smazat") { delete() }
        }
        if (chosen) {
            add("Otevřít v aplikaci") { openWith() }
            if (Trash.contains(active.path)) add("Vrátit z koše") { runJob("Vracení z koše", "restore", selection() ?: return@add, "") }
            add("Přejmenovat") { rename() }
            add("Zobrazit") { viewSelected() }
            add("Upravit") { edit() }
            add("Náhled") { previewSelected() }
            add("Sdílet") { share() }
            add("Zabalit") { pack() }
            add("Rozbalit") { unpack() }
            add("Atributy") { attributes() }
            add("Vlastnosti") { properties() }
        }
        group("Schránka") {
            if (chosen) {
                add("Kopírovat") { toClipboard(false) }
                add("Vyjmout") { toClipboard(true) }
            }
            if (FileClipboard.paths.isNotEmpty()) add("Vložit") { paste() }
            add("Kopírovat cestu") { copyPath() }
        }
        if (Trash.contains(active.path)) add("Vysypat koš") { emptyTrash(Trash.storageOf(active.path)) }
        group("Označování") {
            if (active.marked.isNotEmpty()) add("Zrušit označení") { active.clearMarks() }
            add("Označit vše") { active.markAll() }
            add("Obrátit označení") { active.invertMarks() }
            add("Označit podle masky") { markMatching(true) }
            if (active.marked.isNotEmpty()) add("Zrušit označení podle masky") { markMatching(false) }
            add("Porovnat složky v panelech") { compare() }
        }
        add("Hledat") { find() }
        add("Nový soubor") { create(false) }
        group("Přejít") {
            add("Zpět") { if (!active.step(-1)) toast("Předchozí složka není.") }
            add("Vpřed") { if (!active.step(1)) toast("Další složka není.") }
            add("Historie") { if (active.history.others.isEmpty()) toast("Historie je prázdná.") else showHistory(active) }
            add(if (hotFolders.numberOf(active.path) == null) "Přidat do rychlých složek" else "Odebrat z rychlých složek") { toggleHotFolder() }
            add("Druhý panel na stejnou složku") { other.open(active.path) }
        }
        val settings = active.settings
        group("Zobrazení") {
            if (bothVisible && !isTable) add("Vzhled pro tablet") { changeLook(look.copy(wanted = true)) }
            add("Řazení: ${settings.sort.label}${if (settings.descending) " ↓" else " ↑"}") { chooseSort() }
            add(if (settings.hidden) "Nezobrazovat skryté soubory" else "Zobrazit skryté soubory") { toggleHidden() }
            if (bothVisible) add(if (sizeMap == null) "Mapa velikostí" else "Zavřít mapu velikostí") { toggleSizeMap() }
            if (bothVisible) add(if (preview == null) "Náhled v druhém panelu" else "Zavřít náhled") { togglePreview() }
            add("Obnovit") { run(Command.REFRESH) }
        }
        add("Cloudové účty") { cloud.show() }
        add("Servery a síťové disky") { servers.show() }
        group("Aplikace") {
            add("Nové okno") { newWindow() }
            add("Klávesy a myš") { showText("Klávesy a myš", SHORTCUTS) }
            add("Zkontrolovat aktualizace") { updates.check() }
            add(if (updates.automatic) "Nehledat nové verze automaticky" else "Hledat nové verze automaticky") {
                updates.automatic = !updates.automatic
            }
            add("O aplikaci") { showAbout() }
        }
    }

    private fun showAbout() =
        showText("Salamander RS ${Core.version}", "Dvoupanelový správce souborů inspirovaný Open Salamanderem.\n\nLicence GPL-3.0-or-later. Archivy čte a zapisuje knihovna libarchive.")

    /** The menus of the look for tablets, in the order of [MENUS]. */
    private fun menuEntries(menu: Int): List<MenuEntry?> {
        fun entry(label: String, keys: String, command: Command, checked: Boolean? = null) = MenuEntry(label, keys, checked) { run(command) }
        fun sorted(label: String, keys: String, command: Command, sort: SortBy) = entry(label, keys, command, active.settings.sort == sort)
        val inTrash = Trash.contains(active.path)
        return when (MENUS[menu]) {
            "Soubor" -> listOfNotNull(
                entry("Otevřít v aplikaci…", "Shift+Enter", Command.OPEN_WITH),
                entry("Zobrazit", "F3", Command.VIEW),
                entry("Upravit", "F4", Command.EDIT),
                entry("Přejmenovat…", "F2", Command.RENAME),
                entry("Kopírovat…", "F5", Command.COPY),
                entry("Přesunout…", "F6", Command.MOVE),
                entry("Smazat…", "F8", Command.DELETE),
                MenuEntry("Vrátit z koše") { runJob("Vracení z koše", "restore", selection() ?: return@MenuEntry, "") }.takeIf { inTrash },
                MenuEntry("Vysypat koš…") { emptyTrash(Trash.storageOf(active.path)) }.takeIf { inTrash },
            ) + listOf(
                null,
                entry("Nová složka…", "F7", Command.NEW_FOLDER),
                entry("Nový soubor…", "Shift+F4", Command.NEW_FILE),
                null,
                entry("Zabalit…", "Alt+F5", Command.PACK),
                entry("Rozbalit…", "Alt+F9", Command.UNPACK),
                entry("Sdílet…", "Ctrl+S", Command.SHARE),
                null,
                entry("Vlastnosti…", "Alt+Enter", Command.PROPERTIES),
                entry("Atributy…", "Ctrl+F2", Command.ATTRIBUTES),
                null,
                entry("Konec", "Ctrl+Q", Command.EXIT),
            )
            "Úpravy" -> listOf(
                entry("Kopírovat", "Ctrl+C", Command.CLIP_COPY),
                entry("Vyjmout", "Ctrl+X", Command.CLIP_CUT),
                entry("Vložit", "Ctrl+V", Command.CLIP_PASTE),
                entry("Kopírovat cestu", "Ctrl+Shift+C", Command.COPY_PATH),
                null,
                entry("Označit vše", "Ctrl+A", Command.MARK_ALL),
                entry("Zrušit označení", "Ctrl+D", Command.CLEAR_MARKS),
                entry("Obrátit označení", "Num *", Command.INVERT),
                entry("Označit podle masky…", "Num +", Command.MARK_GROUP),
                entry("Zrušit označení podle masky…", "Num −", Command.UNMARK_GROUP),
                entry("Porovnat složky v panelech", "Shift+F2", Command.COMPARE),
            )
            "Přejít" -> listOf(
                entry("Levý panel…", "Alt+F1", Command.PLACES_LEFT),
                entry("Pravý panel…", "Alt+F2", Command.PLACES_RIGHT),
                entry("Zadat cestu…", "Ctrl+L", Command.PATH),
                null,
                entry("Zpět", "Alt+←", Command.BACK),
                entry("Vpřed", "Alt+→", Command.FORWARD),
                entry("Nadřazená složka", "Backspace", Command.UP),
                entry("Úložiště", "Alt+Home", Command.HOME),
                MenuEntry("Historie…") { if (active.history.others.isEmpty()) toast("Historie je prázdná.") else showHistory(active) },
                null,
                MenuEntry("Mezi rychlými složkami", checked = hotFolders.numberOf(active.path) != null) { toggleHotFolder() },
                entry("Prohodit panely", "Ctrl+U", Command.SWAP_PANELS),
                MenuEntry("Druhý panel na stejnou složku") { other.open(active.path) },
            )
            "Zobrazit" -> listOf(
                sorted("Řadit podle jména", "Ctrl+F3", Command.SORT_NAME, SortBy.NAME),
                sorted("Řadit podle přípony", "Ctrl+F4", Command.SORT_EXTENSION, SortBy.EXTENSION),
                sorted("Řadit podle data", "Ctrl+F5", Command.SORT_DATE, SortBy.DATE),
                sorted("Řadit podle velikosti", "Ctrl+F6", Command.SORT_SIZE, SortBy.SIZE),
                null,
                entry("Náhled souboru", "Ctrl+P", Command.PREVIEW, preview != null),
                entry("Mapa velikostí", "Ctrl+G", Command.SIZE_MAP, sizeMap != null),
                entry("Skryté soubory", "Ctrl+H", Command.HIDDEN, active.settings.hidden),
                entry("Obnovit", "Ctrl+R", Command.REFRESH),
                null,
                MenuEntry("Sloupec Přípona", checked = look.extension) { changeLook(look.copy(extension = !look.extension)) },
                MenuEntry("Sloupec Práva", checked = look.permissions) { changeLook(look.copy(permissions = !look.permissions)) },
                MenuEntry("Lišta tlačítek", checked = look.buttons) { changeLook(look.copy(buttons = !look.buttons)) },
                MenuEntry("Velikost písma…") { chooseFontSize() },
                MenuEntry("Vzhled pro tablet", checked = true) { changeLook(look.copy(wanted = false)) },
            )
            "Nástroje" -> listOf(
                entry("Hledat…", "Alt+F7", Command.FIND),
                entry("Servery a síťové disky…", "Ctrl+K", Command.SERVERS),
                entry("Cloudové účty…", "Ctrl+Shift+K", Command.ACCOUNTS),
                null,
                entry("Nové okno", "Ctrl+N", Command.NEW_WINDOW),
            )
            else -> listOf(
                entry("Klávesy a myš", "F1", Command.HELP),
                MenuEntry("Zkontrolovat aktualizace") { updates.check() },
                MenuEntry("Hledat nové verze automaticky", checked = updates.automatic) { updates.automatic = !updates.automatic },
                null,
                MenuEntry("O aplikaci") { showAbout() },
            )
        }
    }

    private fun chooseSort() {
        val descending = CheckBox(this).apply {
            text = "Sestupně"
            isChecked = active.settings.descending
        }
        var chosen = active.settings.sort.ordinal
        AlertDialog.Builder(this)
            .setTitle("Řadit podle")
            .setSingleChoiceItems(SortBy.entries.map { it.label }.toTypedArray(), chosen) { _, which -> chosen = which }
            .setView(form(descending))
            .setPositiveButton("Použít") { _, _ -> order(SortBy.entries[chosen], descending.isChecked) }
            .setNegativeButton("Zrušit", null)
            .show()
    }

    // Access to files

    private fun hasAccess() = if (Build.VERSION.SDK_INT >= 30) {
        Environment.isExternalStorageManager()
    } else {
        checkSelfPermission(Manifest.permission.WRITE_EXTERNAL_STORAGE) == PackageManager.PERMISSION_GRANTED
    }

    private fun accessRequest() = LinearLayout(this).apply {
        orientation = LinearLayout.VERTICAL
        setPadding(dp(16), dp(12), dp(16), dp(12))
        addView(TextView(context).apply { text = "Aby mohl Salamander pracovat s vašimi soubory, povolte mu k nim přístup." })
        addView(Button(context).apply {
            text = "Povolit přístup k souborům"
            isAllCaps = false
            setOnClickListener { requestAccess() }
        })
    }

    private fun requestAccess() {
        if (Build.VERSION.SDK_INT < 30) {
            requestPermissions(arrayOf(Manifest.permission.READ_EXTERNAL_STORAGE, Manifest.permission.WRITE_EXTERNAL_STORAGE), 1)
            return
        }
        try {
            startActivity(Intent(SystemSettings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION, Uri.fromParts("package", packageName, null)))
        } catch (_: ActivityNotFoundException) {
            startActivity(Intent(SystemSettings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION))
        }
    }

    // The result arrives through onResume, which follows.

    private class Dragged(val panel: PanelView, val entries: List<Entry>, val inArchive: Boolean)

    private companion object {
        /** All open windows of the application and what is being dragged between them; for the UI thread. */
        val windows = mutableSetOf<MainActivity>()
        var dragged: Dragged? = null

        val MENUS = listOf("Soubor", "Úpravy", "Přejít", "Zobrazit", "Nástroje", "Nápověda")

        /** What a held key repeats. */
        val REPEATED = setOf(
            Command.CURSOR_UP, Command.CURSOR_DOWN, Command.PAGE_UP, Command.PAGE_DOWN, Command.MARK, Command.MARK_UP, Command.MARK_DOWN,
        )

        /** The same as in src/textfile.rs; asked before a file is downloaded. */
        const val EDIT_LIMIT = 1024 * 1024L

        /** Stands for a path in the list of places. */
        const val MANAGE_ACCOUNTS = "accounts:"
        const val MANAGE_SERVERS = "servers:"
        const val HISTORY = "history:"
    }
}
