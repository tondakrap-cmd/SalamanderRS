package cz.k4.salamander

import android.app.Activity
import android.app.AlertDialog
import android.text.InputType
import android.view.View
import android.widget.ArrayAdapter
import android.widget.CheckBox
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.Spinner
import android.widget.TextView
import android.widget.Toast
import java.io.File

/** A server with SFTP or a folder shared by SMB; the core keeps them (src/drive/servers.rs). */
class RemoteServer(
    /** Path of its root for the panels. */
    val root: String,
    val id: String,
    val name: String,
    val host: String,
    val port: String,
    val user: String,
    val auth: String,
    val keyFile: String,
    val directory: String,
    val savePassword: Boolean,
    val hasPassword: Boolean,
    val connected: Boolean,
    val protocol: String,
    /** The shared folder and the domain, only for SMB. */
    val share: String,
    val domain: String,
) {
    val isShare get() = protocol == SMB

    /** As the user knows it. */
    val title get() = root.substringAfter("://")
    val label get() = (if (isShare) "Síťový disk: " else "Server: ") + title

    companion object {
        private const val FIELDS = 15
        const val SFTP = "sftp"
        const val SMB = "smb"

        /** The way of signing in, as the core and the user call it. */
        val AUTH = listOf("auto" to "Klíč, potom heslo", "password" to "Jen heslo", "key" to "Jen klíč")

        fun all(): List<RemoteServer> = parse(Core.servers())

        fun parse(answer: String): List<RemoteServer> =
            answer.split('\u0000').chunked(FIELDS).filter { it.size == FIELDS }.map {
                RemoteServer(it[0], it[1], it[2], it[3], it[4], it[5], it[6], it[7], it[8], it[9] == "1", it[10] == "1", it[11] == "1", it[12], it[13], it[14])
            }
    }
}

/**
 * Dialogs for managing the servers. `open` shows a path in the active panel, `view` a text file
 * and `leave` takes the panels away from a server, which they would connect to again.
 */
class Servers(
    private val activity: Activity,
    private val waiting: Waiting,
    private val open: (String) -> Unit,
    private val view: (String) -> Unit,
    private val leave: (String) -> Unit,
) {
    private val log get() = File(activity.filesDir, "remote.log")

    private fun toast(text: String) = Toast.makeText(activity, text, Toast.LENGTH_LONG).show()

    fun show() {
        val servers = RemoteServer.all()
        val actions = servers.map { server ->
            val label = server.title + if (server.connected) " (připojeno)" else ""
            label to { manage(server) }
        } + listOf("Přidat síťový disk (SMB)…" to { edit(null, RemoteServer.SMB) }, "Přidat server SFTP…" to { edit(null, RemoteServer.SFTP) }, "Záznam práce se servery" to { showLog() })
        choose("Servery a síťové disky", actions)
    }

    private fun showLog() = if (log.exists()) view(log.path) else toast("Záznam je zatím prázdný.")

    private fun choose(title: String, actions: List<Pair<String, () -> Unit>>) {
        AlertDialog.Builder(activity)
            .setTitle(title)
            .setItems(actions.map { it.first }.toTypedArray()) { _, which -> actions[which].second() }
            .setNegativeButton("Zavřít", null)
            .show()
    }

    /** Connects, which may ask for a password, and shows the first directory. */
    fun enter(server: RemoteServer) {
        waiting.run("Připojuji se k serveru…", true, { Core.enterServer(server.id).split('\u0000') }) { (error, path) ->
            if (error.isEmpty()) open(path) else toast(error)
        }
    }

    private fun manage(server: RemoteServer) {
        val actions = mutableListOf<Pair<String, () -> Unit>>(
            "Otevřít" to { enter(server) },
            "Upravit údaje" to { edit(server, server.protocol) },
        )
        if (server.connected) actions.add("Odpojit" to { end("disconnect", server) })
        if (server.hasPassword) actions.add("Zapomenout heslo" to { change("forget-password", server.id) { show() } })
        if (!server.isShare) actions.add("Zapomenout klíč serveru" to { forgetKey(server) })
        actions.add("Odebrat ze seznamu" to { remove(server) })
        choose("${server.title}\n" + if (server.isShare) "\\\\${server.host}\\${server.share}" else "${server.user}@${server.host}", actions)
    }

    private fun confirm(title: String, text: String, button: String, action: () -> Unit) {
        AlertDialog.Builder(activity)
            .setTitle(title)
            .setMessage(text)
            .setPositiveButton(button) { _, _ -> action() }
            .setNegativeButton("Zrušit", null)
            .show()
    }

    private fun forgetKey(server: RemoteServer) = confirm(
        "Zapomenout klíč serveru?",
        "Udělejte to jen tehdy, když víte, že server dostal nový klíč. Při dalším připojení se aplikace zeptá na jeho otisk.",
        "Zapomenout",
    ) { change("forget-key", server.id) { toast("Klíč serveru je zapomenutý.") } }

    private fun remove(server: RemoteServer) = confirm(
        "Odebrat ${server.title}?",
        "Soubory na serveru zůstanou. Aplikace jen zapomene server a jeho heslo.",
        "Odebrat",
    ) { end("remove", server) }

    private fun end(job: String, server: RemoteServer) = change(job, server.id) {
        leave(server.root)
        show()
    }

    private fun change(job: String, vararg arguments: String, failed: () -> Unit = {}, done: () -> Unit) {
        waiting.run("Ukládám servery…", false, { Core.changeServer(job, arrayOf(*arguments)) }) { error ->
            if (error.isEmpty()) {
                done()
            } else {
                toast(error)
                failed()
            }
        }
    }

    /** Asks for the data of a new server (`old` is null) or of a known one; `draft` are the last ones. */
    private fun edit(old: RemoteServer?, protocol: String, draft: RemoteServer? = old) {
        fun dp(value: Int) = (value * activity.resources.displayMetrics.density).toInt()
        val content = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(8), dp(20), 0)
        }
        fun <T : View> add(label: String, view: T): T {
            content.addView(TextView(activity).apply {
                text = label
                setPadding(0, dp(12), 0, 0)
            })
            content.addView(view)
            return view
        }
        fun field(label: String, value: String?, type: Int = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS) =
            add(label, EditText(activity).apply {
                setText(value.orEmpty())
                hint = label
                isSingleLine = true
                inputType = type
            })
        val host = field("Adresa serveru", draft?.host)
        val isShare = protocol == RemoteServer.SMB
        val share = if (isShare) field("Sdílená složka", draft?.share) else null
        val user = field(if (isShare) "Uživatel (prázdný pro přístup bez účtu)" else "Uživatel", draft?.user)
        val domain = if (isShare) field("Doména (nepovinná)", draft?.domain) else null
        val port = field("Port", draft?.port ?: if (isShare) "445" else "22", InputType.TYPE_CLASS_NUMBER)
        val name = field("Název (nepovinný)", draft?.name)
        val auth = if (isShare) null else add("Přihlášení", Spinner(activity).apply {
            adapter = ArrayAdapter(activity, android.R.layout.simple_spinner_dropdown_item, RemoteServer.AUTH.map { it.second })
            setSelection(RemoteServer.AUTH.indexOfFirst { it.first == draft?.auth }.coerceAtLeast(0))
        })
        val keyFile = if (isShare) null else field("Soubor se soukromým klíčem (nepovinný)", draft?.keyFile)
        val directory = field("Počáteční složka (nepovinná)", draft?.directory)
        val save = CheckBox(activity).apply {
            text = "Uložit heslo v zařízení"
            isChecked = draft?.savePassword == true || draft?.hasPassword == true
        }
        content.addView(save)
        content.addView(TextView(activity).apply { text = "Na heslo se aplikace zeptá při připojení. Uložené heslo chrání klíč v zabezpečeném úložišti Androidu." })
        AlertDialog.Builder(activity)
            .setTitle((if (old == null) "Přidat " else "Upravit ") + if (isShare) "síťový disk" else "server SFTP")
            .setView(ScrollView(activity).apply { addView(content) })
            .setPositiveButton(if (old == null) "Připojit" else "Uložit") { _, _ ->
                fun EditText.value() = text.toString().trim()
                val entered = RemoteServer(
                    "", old?.id.orEmpty(), name.value(), host.value(), port.value(), user.value(),
                    RemoteServer.AUTH[auth?.selectedItemPosition ?: 0].first, keyFile?.value().orEmpty(), directory.value(),
                    save.isChecked, false, false, protocol, share?.value().orEmpty(), domain?.value().orEmpty(),
                )
                val before = RemoteServer.all().map { it.id }
                change(
                    "put", entered.id, entered.name, entered.host, entered.port, entered.user, entered.auth,
                    entered.keyFile, entered.directory, if (entered.savePassword) "1" else "0",
                    entered.protocol, entered.share, entered.domain,
                    failed = { edit(old, protocol, entered) },
                ) {
                    if (old == null) RemoteServer.all().firstOrNull { it.id !in before }?.let { enter(it) }
                }
            }
            .setNegativeButton("Zrušit", null)
            .show()
    }
}
