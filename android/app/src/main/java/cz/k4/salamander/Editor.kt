package cz.k4.salamander

import android.app.Activity
import android.app.AlertDialog
import android.graphics.Typeface
import android.text.Editable
import android.text.InputType
import android.text.TextWatcher
import android.view.Gravity
import android.view.KeyEvent
import android.view.WindowManager
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.Toast
import java.io.File

/**
 * A simple editor of text files. `path` is a file in the device; for a file on a remote drive its
 * downloaded copy, `target` then is where it came from and `version` the one downloaded. `saved`
 * is called after each saving.
 */
class Editor(
    activity: Activity,
    private val waiting: Waiting,
    private val jobs: JobRunner,
    private val path: String,
    private val target: String,
    private var version: String,
    private val saved: () -> Unit,
) : FullScreen(activity, nameOf(target)) {
    private val isCopy = path != target
    private var format = ""
    private var stored = ""
    private val field = EditText(activity).apply {
        typeface = Typeface.MONOSPACE
        textSize = 13f
        gravity = Gravity.TOP or Gravity.START
        background = null
        inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        setPadding(dp(12), dp(8), dp(12), dp(8))
    }
    private val saveButton = button("Uložit") { save() }

    val isModified get() = field.text.toString() != stored

    init {
        button("Zavřít") { close() }
        body.addView(field, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.MATCH_PARENT))
        setCanceledOnTouchOutside(false)
        window?.setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE)
        field.addTextChangedListener(object : TextWatcher {
            override fun beforeTextChanged(text: CharSequence?, start: Int, count: Int, after: Int) {}
            override fun onTextChanged(text: CharSequence?, start: Int, before: Int, count: Int) {}
            override fun afterTextChanged(text: Editable?) = showState()
        })
        setOnDismissListener { if (isCopy) File(path).parentFile?.deleteRecursively() }
    }

    fun open() = waiting.run("Otevírám ${nameOf(path)}…", true, { Core.openText(path).split('\u0000') }) { (error, read, how, text) ->
        if (error.isNotEmpty()) {
            Toast.makeText(activity, "${nameOf(target)}: $error", Toast.LENGTH_LONG).show()
            return@run
        }
        if (!isCopy) version = read
        format = how
        stored = text
        field.setText(text)
        field.setSelection(0)
        showState()
        show()
    }

    private fun showState() {
        val modified = isModified
        saveButton.isEnabled = modified
        titleView.text = (if (modified) "● " else "") + nameOf(target)
        val notes = listOfNotNull("UTF-8", "s BOM".takeIf { "bom" in format }, "konce řádků Windows".takeIf { "crlf" in format })
        status.text = notes.joinToString(", ") + if (modified) "  ·  neuloženo" else ""
    }

    fun save(force: Boolean = false, then: () -> Unit = {}) {
        val text = field.text.toString()
        val expected = if (force) "" else version
        val finished = { error: String, current: String ->
            when {
                error == CHANGED -> askOverwrite(then)
                error.isNotEmpty() -> Toast.makeText(activity, "Uložení selhalo. $error", Toast.LENGTH_LONG).show()
                else -> {
                    version = current
                    stored = text
                    showState()
                    saved()
                    // The text can be edited while the saving goes on in the background.
                    if (isModified) {
                        Toast.makeText(activity, "Uloženo, ale novější úpravy ještě ne", Toast.LENGTH_LONG).show()
                    } else {
                        Toast.makeText(activity, if (isCopy) "Uloženo a nahráno" else "Uloženo", Toast.LENGTH_SHORT).show()
                        then()
                    }
                }
            }
        }
        if (!isCopy) {
            waiting.run("Ukládám ${nameOf(target)}…", false, {
                Core.saveText(path, text, format, expected)
            }) { answer -> finished(answer.substringBefore('\u0000'), versionFrom(answer)) }
            return
        }
        jobs.start("Nahrávání", { callback ->
            val error = Core.saveText(path, text, format, "").substringBefore('\u0000')
            if (error.isNotEmpty()) return@start "0\u0000$error"
            Core.run("save", arrayOf(path), target, expected, callback)
        }) { answer ->
            // Not asked for afterwards: somebody else could have changed the file already.
            if (answer[0] == "1") Toast.makeText(activity, "Zrušeno", Toast.LENGTH_SHORT).show()
            else finished(answer.getOrElse(1) { "" }, versionFrom(answer.drop(1).joinToString("\u0000")))
        }
    }

    private fun askOverwrite(then: () -> Unit) {
        AlertDialog.Builder(activity)
            .setTitle(if (version == UNKNOWN) "Nejde ověřit, jestli se soubor nezměnil" else "Soubor se mezitím změnil")
            .setMessage(
                (if (version == UNKNOWN) "Mohl ho změnit" else "Změnil ho") +
                    " někdo jiný nebo jiná aplikace. Když ho přepíšete, ty změny se ztratí."
            )
            .setPositiveButton("Přepsat") { _, _ -> save(true, then) }
            .setNegativeButton("Zpět k úpravám", null)
            .show()
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        val isSave = event.keyCode == KeyEvent.KEYCODE_F2 || event.isCtrlPressed && event.keyCode == KeyEvent.KEYCODE_S
        if (!isSave || event.action != KeyEvent.ACTION_DOWN) return super.dispatchKeyEvent(event)
        if (isModified && event.repeatCount == 0) save()
        return true
    }

    fun close() {
        if (!isModified) return dismiss()
        AlertDialog.Builder(activity)
            .setTitle("Uložit změny?")
            .setMessage("Soubor ${nameOf(target)} má neuložené změny.")
            .setPositiveButton("Uložit") { _, _ -> save { dismiss() } }
            .setNegativeButton("Zahodit") { _, _ -> dismiss() }
            .setNeutralButton("Zpět", null)
            .show()
    }

    @Deprecated("Deprecated in Java")
    override fun onBackPressed() = close()

    companion object {
        /** An answer of the core, see src/textfile.rs. */
        private const val CHANGED = "changed"

        /** Differs from every version, so the next saving asks. An empty one would not be checked. */
        private const val UNKNOWN = "unknown"

        fun versionOf(path: String) = versionFrom(Core.version(path))

        fun versionFrom(answer: String): String {
            val (error, version) = answer.split('\u0000', limit = 2) + ""
            return if (error.isEmpty() && version.isNotEmpty()) version else UNKNOWN
        }
    }
}
