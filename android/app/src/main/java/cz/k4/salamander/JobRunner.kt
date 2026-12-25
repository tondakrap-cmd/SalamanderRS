package cz.k4.salamander

import android.app.Activity
import android.app.AlertDialog
import android.text.TextUtils
import android.text.format.Formatter
import android.view.Gravity
import android.view.WindowManager
import android.widget.Button
import android.widget.CheckBox
import android.widget.LinearLayout
import android.widget.ProgressBar
import android.widget.TextView
import android.widget.Toast
import java.io.File
import java.util.concurrent.SynchronousQueue
import kotlin.concurrent.thread

/** Runs one job of the core in a thread, with a progress dialog and conflict questions. */
class JobRunner(private val activity: Activity) {
    private val replies = SynchronousQueue<Int>()
    @Volatile private var closed = false

    /** The answer for all further directories; "all" for them must not cover files too. */
    @Volatile private var directories: Int? = null
    private var dialog: AlertDialog? = null

    var running = false
        private set

    /** A job runs in this or another window. */
    val isBusy get() = busy

    private fun dp(value: Int) = (value * activity.resources.displayMetrics.density).toInt()

    /** How the running job is cancelled. */
    private var cancelJob: () -> Unit = {}

    /**
     * `job` runs in the background; `done` gets the fields of its answer in the UI thread. Returns
     * false, after telling the user, when another job runs.
     */
    fun start(
        title: String,
        job: (Core.Callback) -> String,
        cancel: () -> Unit = Core::cancel,
        message: String = "Připravuji…",
        done: (List<String>) -> Unit,
    ): Boolean {
        if (busy) {
            Toast.makeText(activity, "Předchozí operace ještě běží, možná v jiném okně.", Toast.LENGTH_LONG).show()
            return false
        }
        running = true
        busy = true
        cancelJob = cancel
        directories = null
        val current = TextView(activity).apply {
            maxLines = 2
            ellipsize = TextUtils.TruncateAt.MIDDLE
            text = message
        }
        val bar = ProgressBar(activity, null, android.R.attr.progressBarStyleHorizontal).apply {
            max = 1000
            isIndeterminate = true
        }
        val amount = TextView(activity)
        // Shows that the application lives while the bar stands still at a slow file.
        val header = LinearLayout(activity).apply {
            gravity = Gravity.CENTER_VERTICAL
            addView(ProgressBar(activity), LinearLayout.LayoutParams(dp(24), dp(24)).apply { marginEnd = dp(12) })
            addView(current, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        }
        val content = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(24), dp(16), dp(24), dp(8))
            addView(header)
            addView(bar, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, dp(32)))
            addView(amount)
        }
        val dialog = AlertDialog.Builder(activity)
            .setTitle(title)
            .setView(content)
            .setCancelable(false)
            .setNegativeButton("Zrušit", null)
            .create()
        dialog.show()
        this.dialog = dialog
        dialog.getButton(AlertDialog.BUTTON_NEGATIVE).setOnClickListener {
            cancel()
            it.isEnabled = false
            current.text = "Ruším…"
        }
        activity.window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        OperationService.start(activity)

        val callback = object : Core.Callback {
            override fun progress(path: String, remaining: String, done: Long, total: Long): Int {
                activity.runOnUiThread {
                    if (closed) return@runOnUiThread
                    current.text = nameOf(path)
                    bar.isIndeterminate = total <= 0
                    if (total > 0) {
                        bar.progress = (done * 1000.0 / total).toInt()
                        val size = "${Formatter.formatFileSize(activity, done)} z ${Formatter.formatFileSize(activity, total)}"
                        amount.text = if (remaining.isEmpty()) size else "$size, $remaining"
                    }
                }
                return 0
            }

            override fun lowSpace(needed: Long, available: Long): Int {
                activity.runOnUiThread { askSpace(needed, available) }
                return replies.take()
            }

            override fun conflict(source: String, target: String): Int {
                // The disk is asked here, not in the UI thread.
                val merge = File(source).isDirectory && File(target).isDirectory
                directories?.takeIf { merge }?.let { return it }
                val details = if (merge) {
                    "Obsah složek se sloučí; na stejnojmenné soubory se aplikace zeptá."
                } else {
                    "Zdroj: ${describe(source)}\nCíl: ${describe(target)}"
                }
                activity.runOnUiThread { askConflict(target, merge, details) }
                return replies.take()
            }
        }
        thread(name = "job") {
            val answer = try {
                job(callback).split('\u0000')
            } catch (error: RuntimeException) {
                listOf("0", error.message ?: error.toString())
            }
            activity.runOnUiThread {
                running = false
                busy = false
                OperationService.stop(activity)
                if (closed) return@runOnUiThread
                activity.window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
                dialog.dismiss()
                this.dialog = null
                done(answer)
            }
        }
        return true
    }

    private fun askSpace(needed: Long, available: Long) {
        if (closed) {
            reply(0)
            return
        }
        val sizes = listOf(needed, available).map { Formatter.formatFileSize(activity, it) }
        AlertDialog.Builder(activity)
            .setTitle("Málo místa")
            .setMessage("Data mají ${sizes[0]}, ale v cíli je volných jen ${sizes[1]}. Operace nejspíš skončí v polovině.")
            .setCancelable(false)
            .setPositiveButton("Přesto pokračovat") { _, _ -> reply(1) }
            .setNegativeButton("Ukončit") { _, _ -> reply(0) }
            .show()
    }

    private fun askConflict(target: String, merge: Boolean, details: String) {
        if (closed) {
            reply(Core.ABORT)
            return
        }
        val all = CheckBox(activity).apply { text = if (merge) "Použít pro všechny další složky" else "Použít pro všechny další" }
        // The dialog has room for three buttons only.
        val both = Button(activity, null, android.R.attr.borderlessButtonStyle).apply {
            text = if (merge) "Ponechat obě složky" else "Ponechat oba soubory"
        }
        val content = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(8), dp(20), 0)
            addView(all)
            addView(both, LinearLayout.LayoutParams(LinearLayout.LayoutParams.WRAP_CONTENT, LinearLayout.LayoutParams.WRAP_CONTENT))
        }
        fun answer(one: Int, every: Int) {
            if (merge && all.isChecked) directories = one
            reply(if (all.isChecked && !merge) every else one)
        }
        val question = AlertDialog.Builder(activity)
            .setTitle(if (merge) "Složka již existuje" else "Soubor již existuje")
            .setMessage("${nameOf(target)}\n\n$details")
            .setView(content)
            .setCancelable(false)
            .setPositiveButton(if (merge) "Sloučit" else "Přepsat") { _, _ -> answer(Core.OVERWRITE, Core.OVERWRITE_ALL) }
            .setNegativeButton("Přeskočit") { _, _ -> answer(Core.SKIP, Core.SKIP_ALL) }
            .setNeutralButton("Ukončit") { _, _ -> reply(Core.ABORT) }
            .show()
        both.setOnClickListener {
            question.dismiss()
            answer(Core.KEEP_BOTH, Core.KEEP_BOTH_ALL)
        }
    }

    /** Asks the disk or a remote drive, so not for the UI thread. */
    private fun describe(path: String): String {
        val (size, modified) = if (isRemote(path)) {
            Core.stat(path).split('\u0000').map { it.toLongOrNull() }
        } else {
            File(path).let { listOf(it.length(), it.lastModified() / 1000) }
        }
        val date = java.text.DateFormat.getDateTimeInstance(java.text.DateFormat.SHORT, java.text.DateFormat.SHORT)
        return listOfNotNull(
            size?.let { Formatter.formatFileSize(activity, it) },
            modified?.let { date.format(java.util.Date(it * 1000)) },
        ).joinToString(", ").ifEmpty { "nezjištěno" }
    }

    /** The job thread is already waiting in take() or is just about to. */
    private fun reply(action: Int) {
        thread(name = "reply") { replies.put(action) }
    }

    private companion object {
        /** The core does one job at a time for all windows; used in the UI thread. */
        var busy = false
    }

    /** The activity is going away for good; the job must not wait for an answer. */
    fun close() {
        closed = true
        dialog?.dismiss()
        dialog = null
        if (running) {
            cancelJob()
            thread(name = "reply", isDaemon = true) { replies.offer(Core.ABORT, 5, java.util.concurrent.TimeUnit.SECONDS) }
        }
    }
}
