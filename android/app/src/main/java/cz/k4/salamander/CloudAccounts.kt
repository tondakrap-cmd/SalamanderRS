package cz.k4.salamander

import android.app.Activity
import android.app.AlertDialog
import android.content.ActivityNotFoundException
import android.content.Intent
import android.net.Uri
import android.text.InputType
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast

/** An account of OneDrive or Google Drive; the core keeps them (src/drive). */
class CloudAccount(
    /** Path of its root for the panels. */
    val root: String,
    val kind: String,
    val name: String,
    val clientId: String,
    val clientSecret: String,
    val tenant: String,
    val user: String,
    val signedIn: Boolean,
) {
    val isGoogle get() = kind == GOOGLE
    val label get() = "${if (isGoogle) "Google Drive" else "OneDrive"}: $name"

    companion object {
        const val ONEDRIVE = "onedrive"
        const val GOOGLE = "gdrive"
        private const val FIELDS = 8

        fun all(): List<CloudAccount> = parse(Core.cloudAccounts())

        fun parse(answer: String): List<CloudAccount> =
            answer.split('\u0000').chunked(FIELDS).filter { it.size == FIELDS }.map {
                CloudAccount(it[0], it[1], it[2], it[3], it[4], it[5], it[6], it[7] == "1")
            }
    }
}

/** Dialogs for managing the accounts. `open` shows a path in the active panel. */
class CloudAccounts(
    private val activity: Activity,
    private val jobs: JobRunner,
    private val waiting: Waiting,
    private val open: (String) -> Unit,
) {
    private fun toast(text: String) = Toast.makeText(activity, text, Toast.LENGTH_LONG).show()

    fun show() {
        val accounts = CloudAccount.all()
        val labels = accounts.map { it.label + if (it.signedIn) "" else " (nepřihlášeno)" } +
            listOf("Přidat OneDrive…", "Přidat Google Drive…")
        AlertDialog.Builder(activity)
            .setTitle("Cloudové účty")
            .setItems(labels.toTypedArray()) { _, which ->
                when (which - accounts.size) {
                    0 -> edit(null, CloudAccount.ONEDRIVE)
                    1 -> edit(null, CloudAccount.GOOGLE)
                    else -> manage(accounts[which])
                }
            }
            .setNegativeButton("Zavřít", null)
            .show()
    }

    /** Shows the files, after signing in when it is needed. */
    fun enter(account: CloudAccount) = if (account.signedIn) open(account.root) else signIn(account.kind, account.name)

    private fun manage(account: CloudAccount) {
        val actions = listOf<Pair<String, () -> Unit>>(
            (if (account.signedIn) "Otevřít" else "Přihlásit") to { enter(account) },
            "Upravit údaje" to { edit(account, account.kind) },
            "Přihlásit znovu" to { signIn(account.kind, account.name) },
            "Odebrat z aplikace" to { remove(account) },
        ).filter { account.signedIn || it.first != "Přihlásit znovu" }
        AlertDialog.Builder(activity)
            .setTitle(account.label + if (account.user.isEmpty() || account.user == account.name) "" else "\n${account.user}")
            .setItems(actions.map { it.first }.toTypedArray()) { _, which -> actions[which].second() }
            .setNegativeButton("Zavřít", null)
            .show()
    }

    private fun remove(account: CloudAccount) {
        AlertDialog.Builder(activity)
            .setTitle("Odebrat ${account.label}?")
            .setMessage("Soubory v cloudu zůstanou. Aplikace jen zapomene účet a jeho přihlášení.")
            .setPositiveButton("Odebrat") { _, _ -> change("remove", account.kind, account.name) { show() } }
            .setNegativeButton("Zrušit", null)
            .show()
    }

    private fun change(job: String, vararg arguments: String, failed: () -> Unit = {}, done: () -> Unit) {
        waiting.run("Ukládám cloudové účty…", false, { Core.changeAccount(job, arrayOf(*arguments)) }) { error ->
            if (error.isEmpty()) {
                done()
            } else {
                toast(error)
                failed()
            }
        }
    }

    private class Draft(val name: String, val clientId: String, val clientSecret: String, val tenant: String)

    /** Asks for the data of a new account (`old` is null) or of a known one. */
    private fun edit(old: CloudAccount?, kind: String, draft: Draft? = null) {
        val google = kind == CloudAccount.GOOGLE
        fun dp(value: Int) = (value * activity.resources.displayMetrics.density).toInt()
        val content = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(8), dp(20), 0)
        }
        content.addView(TextView(activity).apply {
            text = "Služba vyžaduje vlastní registraci aplikace, je zdarma. Postup ukáže tlačítko Návod."
        })
        fun field(label: String, value: String): EditText {
            val field = EditText(activity).apply {
                setText(value)
                hint = label
                isSingleLine = true
                inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
            }
            content.addView(TextView(activity).apply {
                text = label
                setPadding(0, dp(12), 0, 0)
            })
            content.addView(field)
            return field
        }
        val name = field("Název účtu", draft?.name ?: old?.name ?: if (google) "Google" else "OneDrive")
        val clientId = field(if (google) "Client ID" else "ID aplikace (client ID)", draft?.clientId ?: old?.clientId.orEmpty())
        val secret = if (google) field("Client secret", draft?.clientSecret ?: old?.clientSecret.orEmpty()) else null
        val tenant = if (google) null else field("Tenant (jen pro registraci omezenou na firmu)", draft?.tenant ?: old?.tenant.orEmpty())
        AlertDialog.Builder(activity)
            .setTitle(if (google) "Google Drive" else "OneDrive")
            .setView(android.widget.ScrollView(activity).apply { addView(content) })
            .setPositiveButton(if (old == null) "Přihlásit" else "Uložit") { _, _ ->
                fun EditText?.value() = this?.text?.toString()?.trim().orEmpty()
                val entered = Draft(name.value(), clientId.value(), secret.value(), tenant.value())
                change(
                    "put", kind, old?.name.orEmpty(), entered.name, entered.clientId, entered.clientSecret, entered.tenant,
                    failed = { edit(old, kind, entered) },
                ) {
                    val saved = CloudAccount.all().firstOrNull { it.kind == kind && it.name == entered.name }
                    if (saved?.signedIn == false) signIn(kind, entered.name)
                }
            }
            .setNegativeButton("Zrušit", null)
            .setNeutralButton("Návod") { _, _ -> browse(GUIDE) }
            .show()
    }

    private fun browse(address: String): Boolean = try {
        activity.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(address)))
        true
    } catch (_: ActivityNotFoundException) {
        toast("V zařízení není prohlížeč.")
        false
    }

    private fun signIn(kind: String, name: String) {
        if (jobs.isBusy) return toast("Předchozí operace ještě běží.")
        waiting.run("Připravuji přihlášení…", true, { Core.startSignIn(kind, name).split('\u0000') }) { (error, address) ->
            if (error.isNotEmpty()) return@run toast(error)
            // The job keeps the application running while the browser is in front of it.
            val started = jobs.start(
                "Přihlášení",
                { Core.finishSignIn() },
                message = "Přihlaste se v prohlížeči a pak se vraťte sem.",
            ) { (failure) ->
                val account = CloudAccount.all().firstOrNull { it.kind == kind && it.name == name }
                if (failure.isNotEmpty()) toast(failure) else account?.let { open(it.root) }
            }
            // Another window could have begun a job in the meantime, which must not be cancelled.
            if (started && !browse(address)) Core.cancel()
        }
    }

    private companion object {
        const val GUIDE = "https://github.com/tondakrap-cmd/SalamanderRS#registrace-pro-cloud"
    }
}
