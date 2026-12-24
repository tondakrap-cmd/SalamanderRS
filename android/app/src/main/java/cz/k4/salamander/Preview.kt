package cz.k4.salamander

import android.app.Activity
import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Color
import android.graphics.Matrix
import android.graphics.pdf.PdfRenderer
import android.media.ExifInterface
import android.os.ParcelFileDescriptor
import android.text.TextUtils
import android.text.format.Formatter
import android.view.Gravity
import android.view.View
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.TextView
import java.io.File
import java.io.IOException
import kotlin.concurrent.thread

/** What the preview shows: a picture, a text, or only the note. */
class Preview(val picture: Bitmap?, val text: FileText?, val note: String) {
    companion object {
        private val PICTURES = setOf("jpg", "jpeg", "png", "gif", "webp", "bmp", "heic", "heif")
        private const val LONGEST_SIDE = 2048

        /** Not for the UI thread. */
        fun load(context: Context, path: String): Preview = try {
            when (nameOf(path).substringAfterLast('.', "").lowercase()) {
                in PICTURES -> picture(path)
                "pdf" -> document(path)
                else -> FileText.read(path, "").let { text ->
                    val note = "${if (text.isHex) "binární soubor" else text.form}, ${Formatter.formatFileSize(context, text.size)}"
                    if (text.error.isEmpty()) Preview(null, text, note) else Preview(null, null, text.error)
                }
            }
        } catch (error: IOException) {
            Preview(null, null, "Náhled nelze zobrazit: ${error.message}")
        } catch (error: RuntimeException) {
            // Damaged or locked documents.
            Preview(null, null, "Náhled nelze zobrazit: ${error.message}")
        } catch (_: OutOfMemoryError) {
            Preview(null, null, "Obrázek je na náhled příliš velký.")
        }

        private fun picture(path: String): Preview {
            val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
            BitmapFactory.decodeFile(path, bounds)
            if (bounds.outWidth <= 0) return Preview(null, null, "Obrázek nelze načíst.")
            var sample = 1
            while (maxOf(bounds.outWidth, bounds.outHeight) / sample > LONGEST_SIDE) sample *= 2
            val decoded = BitmapFactory.decodeFile(path, BitmapFactory.Options().apply { inSampleSize = sample })
                ?: return Preview(null, null, "Obrázek nelze načíst.")
            return Preview(upright(decoded, path), null, "${bounds.outWidth} × ${bounds.outHeight} px")
        }

        /** Phones store photos as the sensor sees them and only note how to turn them. */
        private fun upright(picture: Bitmap, path: String): Bitmap {
            val orientation = try {
                ExifInterface(path).getAttributeInt(ExifInterface.TAG_ORIENTATION, ExifInterface.ORIENTATION_NORMAL)
            } catch (_: IOException) {
                ExifInterface.ORIENTATION_NORMAL
            }
            val angle = when (orientation) {
                ExifInterface.ORIENTATION_ROTATE_90 -> 90f
                ExifInterface.ORIENTATION_ROTATE_180 -> 180f
                ExifInterface.ORIENTATION_ROTATE_270 -> 270f
                else -> return picture
            }
            return Bitmap.createBitmap(picture, 0, 0, picture.width, picture.height, Matrix().apply { postRotate(angle) }, true)
        }

        private fun document(path: String): Preview =
            ParcelFileDescriptor.open(File(path), ParcelFileDescriptor.MODE_READ_ONLY).use { file ->
                PdfRenderer(file).use { document ->
                    if (document.pageCount == 0) return Preview(null, null, "Dokument nemá žádnou stránku.")
                    document.openPage(0).use { page ->
                        val scale = minOf(1600f / page.width, LONGEST_SIDE.toFloat() / page.height, 3f)
                        val width = maxOf(1, (page.width * scale).toInt())
                        val picture = Bitmap.createBitmap(width, maxOf(1, (page.height * scale).toInt()), Bitmap.Config.ARGB_8888)
                        picture.eraseColor(Color.WHITE)
                        page.render(picture, null, null, PdfRenderer.Page.RENDER_MODE_FOR_DISPLAY)
                        Preview(picture, null, "PDF, strana 1 z ${document.pageCount}")
                    }
                }
            }
    }
}

/** Shows one file; also stands in for a panel when the quick preview is on. */
class PreviewPane(context: Context) : LinearLayout(context) {
    private val name = TextView(context)
    private val note = TextView(context)
    private val picture = ImageView(context)
    private val lines = TextLines(context)
    private var generation = 0

    init {
        orientation = VERTICAL
        setBackgroundColor(context.getColor(R.color.background))
        val space = (12 * resources.displayMetrics.density).toInt()
        for (view in listOf(name, note)) {
            view.setPadding(space, space / 2, space, space / 2)
            view.isSingleLine = true
            view.ellipsize = TextUtils.TruncateAt.MIDDLE
            view.setBackgroundColor(context.getColor(R.color.bar))
            view.setTextColor(context.getColor(R.color.secondary))
        }
        picture.scaleType = ImageView.ScaleType.FIT_CENTER
        addView(name)
        for (view in listOf(picture, lines)) addView(view, LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f))
        addView(note)
        note.gravity = Gravity.CENTER
        say("", "Klepněte na soubor v seznamu.")
    }

    private fun say(title: String, text: String) {
        generation++
        name.text = title
        note.text = text
        picture.setImageDrawable(null)
        picture.visibility = INVISIBLE
        lines.visibility = GONE
    }

    /** Shows `entry`, or only says why not. */
    fun show(entry: Entry, inArchive: Boolean) {
        when {
            entry.isDirectory -> say(entry.name, "Složka")
            isRemote(entry.path) || inArchive -> say(entry.name, "Náhled ukazuje jen soubory v zařízení.")
            entry.kind == 'o' -> say(entry.name, "Není to soubor.")
            else -> show(entry.path)
        }
    }

    fun show(path: String) {
        say(nameOf(path), "Načítám…")
        val run = generation
        thread(name = "preview") {
            val loaded = Preview.load(context, path)
            post {
                if (run != generation) return@post
                note.text = loaded.note
                loaded.picture?.let { picture.setImageBitmap(it) }
                loaded.text?.let { lines.show(it) }
                picture.visibility = if (loaded.text == null) VISIBLE else GONE
                lines.visibility = if (loaded.text == null) GONE else VISIBLE
            }
        }
    }
}

/** The preview over the whole screen, for phones with one panel. */
class PreviewWindow(activity: Activity, path: String) : FullScreen(activity, nameOf(path)) {
    init {
        button("Zavřít") { dismiss() }
        status.visibility = View.GONE
        val pane = PreviewPane(activity)
        body.addView(pane, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.MATCH_PARENT))
        pane.show(path)
    }
}
