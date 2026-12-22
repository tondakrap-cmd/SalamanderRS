package cz.k4.salamander

import android.content.ContentProvider
import android.content.ContentValues
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.provider.OpenableColumns
import android.webkit.MimeTypeMap
import java.io.File
import java.io.FileNotFoundException

/**
 * Hands files over to other applications. It is not exported, so they can open only the
 * addresses granted to them when the user opens or shares a file, and only for reading.
 */
class SharedFiles : ContentProvider() {
    override fun onCreate() = true

    private fun file(uri: Uri) = File(uri.path ?: throw FileNotFoundException())

    override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
        if (mode != "r") throw FileNotFoundException("jen pro čtení")
        return ParcelFileDescriptor.open(file(uri), ParcelFileDescriptor.MODE_READ_ONLY)
    }

    override fun getType(uri: Uri) = typeOf(uri.path.orEmpty())

    override fun query(uri: Uri, projection: Array<String>?, selection: String?, args: Array<String>?, order: String?): Cursor {
        val file = file(uri)
        val columns = projection ?: arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE)
        val cursor = MatrixCursor(columns)
        cursor.addRow(
            columns.map {
                when (it) {
                    OpenableColumns.DISPLAY_NAME -> file.name
                    OpenableColumns.SIZE -> file.length()
                    else -> null
                }
            },
        )
        return cursor
    }

    override fun insert(uri: Uri, values: ContentValues?): Uri? = null
    override fun delete(uri: Uri, selection: String?, args: Array<String>?) = 0
    override fun update(uri: Uri, values: ContentValues?, selection: String?, args: Array<String>?) = 0

    companion object {
        fun uri(packageName: String, path: String): Uri =
            Uri.Builder().scheme("content").authority("$packageName.files").path(path).build()

        fun typeOf(path: String): String =
            MimeTypeMap.getSingleton().getMimeTypeFromExtension(nameOf(path).substringAfterLast('.', "").lowercase())
                ?: "application/octet-stream"
    }
}
