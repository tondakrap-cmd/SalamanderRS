package cz.k4.salamander

import android.annotation.SuppressLint
import android.app.Activity
import android.app.AlertDialog
import android.content.Context
import android.os.Environment
import android.os.Handler
import android.os.Looper
import android.text.TextUtils
import android.util.TypedValue
import android.view.Gravity
import android.widget.LinearLayout
import android.widget.ProgressBar
import android.widget.TextView
import android.widget.Toast
import kotlin.concurrent.thread

/** Work that takes longer than this many milliseconds is announced. */
const val NOTICE_DELAY = 400L

/** How messages call a file or directory. */
fun placeName(path: String): String =
    if (path == Environment.getExternalStorageDirectory().path) "úložiště" else nameOf(path)

/** An animation with a text and an explanation below it. */
@SuppressLint("ViewConstructor")
class WaitingRow(context: Context, detail: String) : LinearLayout(context) {
    private val label = TextView(context)

    var text: CharSequence
        get() = label.text
        set(value) {
            label.text = value
        }

    init {
        fun dp(value: Int) = (value * resources.displayMetrics.density).toInt()
        orientation = HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
        accessibilityLiveRegion = ACCESSIBILITY_LIVE_REGION_POLITE
        label.apply {
            setTextColor(context.getColor(R.color.text))
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 16f)
            maxLines = 2
            ellipsize = TextUtils.TruncateAt.END
        }
        val texts = LinearLayout(context).apply {
            orientation = VERTICAL
            addView(label)
            addView(TextView(context).apply {
                text = detail
                setTextColor(context.getColor(R.color.secondary))
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 13f)
            })
        }
        addView(ProgressBar(context), LayoutParams(dp(36), dp(36)).apply { marginEnd = dp(16) })
        addView(texts, LayoutParams(0, LayoutParams.WRAP_CONTENT, 1f))
    }
}

/**
 * Runs short work with files in a thread, because a slow card can stop even a simple
 * question for seconds. When it takes long, a dialog with an animation says so.
 */
class Waiting(private val activity: Activity) {
    private val handler = Handler(Looper.getMainLooper())
    private var closed = false

    /** The work the user waits for; there is one at a time. */
    private var current: Work? = null

    private inner class Work(val text: String, val cancellable: Boolean) {
        var cancelled = false
        private var dialog: AlertDialog? = null
        val notice = Runnable { show() }

        fun show() {
            if (closed || activity.isFinishing || dialog != null) return
            if (Prompts.asking) {
                handler.postDelayed(notice, NOTICE_DELAY)
                return
            }
            val row = WaitingRow(activity, "Aplikace pracuje a čeká na odpověď úložiště.").apply {
                val space = (24 * resources.displayMetrics.density).toInt()
                setPadding(space, space, space, space / 3)
                text = this@Work.text
            }
            dialog = AlertDialog.Builder(activity)
                .setView(row)
                .setNegativeButton(if (cancellable) "Zrušit" else "Pokračovat na pozadí") { _, _ -> dismiss() }
                .setOnCancelListener { dismiss() }
                .create()
                .apply {
                    setCanceledOnTouchOutside(false)
                    show()
                }
        }

        /** The user does not want to wait any more. */
        private fun dismiss() {
            cancelled = cancellable
            leave()
        }

        fun leave() {
            handler.removeCallbacks(notice)
            dialog?.dismiss()
            dialog = null
            if (current === this) current = null
        }
    }

    /**
     * `done` gets the result in the UI thread. Reading is `cancellable`: its result is then
     * dropped. A change of files cannot be taken back, so it is only left to finish alone.
     */
    fun <T> run(text: String, cancellable: Boolean, work: () -> T, done: (T) -> Unit) {
        current?.let { return it.show() }
        val waiting = Work(text, cancellable)
        current = waiting
        handler.postDelayed(waiting.notice, NOTICE_DELAY)
        thread(name = "waiting") {
            val result = try {
                Result.success(work())
            } catch (error: RuntimeException) {
                Result.failure(error)
            }
            handler.post {
                waiting.leave()
                if (closed || waiting.cancelled) return@post
                result.fold(done) { Toast.makeText(activity, it.message ?: it.toString(), Toast.LENGTH_LONG).show() }
            }
        }
    }

    /** The activity is going away for good. */
    fun close() {
        current?.leave()
        closed = true
    }
}
