package cz.k4.salamander

import android.app.Activity
import android.app.AlertDialog
import android.text.InputType
import android.view.WindowManager
import android.widget.CheckBox
import android.widget.EditText
import android.widget.LinearLayout
import java.util.concurrent.CompletableFuture

/** Questions of the core while it connects to a server. */
object Prompts {
    @Volatile private var activity: Activity? = null

    /** The dialog waiting for an answer; it ends together with its activity. */
    private var refuse: (() -> Unit)? = null

    /** A question is on the screen; nothing should cover it. */
    val asking get() = refuse != null

    fun attach(activity: Activity) {
        this.activity = activity
    }

    /** In the UI thread, when the activity is going away for good. */
    fun detach(activity: Activity) {
        if (this.activity !== activity) return
        this.activity = null
        refuse?.invoke()
    }

    /**
     * Called by the core from its working thread (src/android.rs). `question` has the kind, its
     * text, another one, "1" when it is asked again, and "1" for the initial state of the choice.
     * Returns the entered text and "1" when it should be stored, or null for a refusal.
     */
    @JvmStatic
    fun ask(server: String, question: Array<String>): Array<String>? {
        val activity = activity ?: return null
        val answer = CompletableFuture<Array<String>?>()
        activity.runOnUiThread {
            if (activity.isDestroyed || this.activity !== activity) answer.complete(null) else show(activity, server, question, answer)
        }
        return answer.get()
    }

    private fun show(activity: Activity, server: String, question: Array<String>, answer: CompletableFuture<Array<String>?>) {
        val (kind, text, detail, again, choice) = question
        val builder = AlertDialog.Builder(activity).setTitle(server).setCancelable(false)
        var field: EditText? = null
        var save: CheckBox? = null
        if (kind == "key") {
            builder.setMessage(
                "K tomuto serveru se připojujete poprvé. Ověřte, že otisk jeho klíče souhlasí s tím, " +
                    "který zná správce serveru:\n\n$detail\n$text\n\nPokud nesouhlasí, může se za server někdo vydávat.",
            )
        } else {
            val visible = kind == "challenge" && choice == "1"
            field = EditText(activity).apply {
                isSingleLine = true
                inputType = InputType.TYPE_CLASS_TEXT or
                    if (visible) InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS else InputType.TYPE_TEXT_VARIATION_PASSWORD
            }
            if (kind == "password") {
                save = CheckBox(activity).apply {
                    this.text = "Uložit heslo v zařízení"
                    isChecked = choice == "1"
                }
            }
            val wrong = if (again == "1") "Heslo nesouhlasí, zkuste to znovu.\n" else ""
            builder.setMessage(
                wrong + when (kind) {
                    "password" -> "Heslo k serveru:"
                    "passphrase" -> "Heslo ke klíči ${nameOf(text)}:"
                    else -> text.ifEmpty { "Server se ptá na další údaj:" }
                },
            )
            val space = (20 * activity.resources.displayMetrics.density).toInt()
            builder.setView(
                LinearLayout(activity).apply {
                    orientation = LinearLayout.VERTICAL
                    setPadding(space, 0, space, 0)
                    addView(field)
                    save?.let { addView(it) }
                },
            )
        }
        builder.setPositiveButton(if (kind == "key") "Důvěřovat" else "Pokračovat") { _, _ ->
            answer.complete(arrayOf(field?.text?.toString().orEmpty(), if (save?.isChecked == true) "1" else ""))
        }
        builder.setNegativeButton("Zrušit") { _, _ -> answer.complete(null) }
        val dialog = builder.create()
        // Passwords do not belong in screenshots and the list of recent applications.
        if (kind != "key") dialog.window?.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        dialog.window?.setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_STATE_VISIBLE)
        val previous = refuse
        val mine = {
            answer.complete(null)
            dialog.dismiss()
            previous?.invoke()
            Unit
        }
        refuse = mine
        dialog.setOnDismissListener { if (refuse === mine) refuse = previous }
        dialog.show()
        field?.requestFocus()
    }
}
