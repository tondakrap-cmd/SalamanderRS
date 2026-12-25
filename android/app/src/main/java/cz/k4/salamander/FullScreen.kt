package cz.k4.salamander

import android.app.Activity
import android.app.Dialog
import android.graphics.Typeface
import android.os.Build
import android.text.TextUtils
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.WindowInsets
import android.widget.Button
import android.widget.LinearLayout
import android.widget.TextView

/** Keeps the content of a window away from the bars of the system and from the keyboard. */
fun keepInside(root: View) = root.setOnApplyWindowInsetsListener { view, insets ->
    if (Build.VERSION.SDK_INT >= 30) {
        val bars = insets.getInsets(WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout() or WindowInsets.Type.ime())
        view.setPadding(bars.left, bars.top, bars.right, bars.bottom)
        WindowInsets.CONSUMED
    } else {
        @Suppress("DEPRECATION")
        view.setPadding(insets.systemWindowInsetLeft, insets.systemWindowInsetTop, insets.systemWindowInsetRight, insets.systemWindowInsetBottom)
        @Suppress("DEPRECATION")
        insets.consumeSystemWindowInsets()
    }
}

/** A window over the whole screen with a title, buttons and a line with the state at the bottom. */
open class FullScreen(protected val activity: Activity, title: String) : Dialog(activity, R.style.AppTheme) {
    protected val titleView = TextView(activity).apply {
        text = title
        isSingleLine = true
        ellipsize = TextUtils.TruncateAt.MIDDLE
        setTypeface(typeface, Typeface.BOLD)
        setTextColor(activity.getColor(R.color.text))
    }
    private val buttons = LinearLayout(activity)
    protected val status = TextView(activity).apply {
        setPadding(dp(12), dp(6), dp(12), dp(6))
        setTextColor(activity.getColor(R.color.secondary))
        textSize = 12f
        isSingleLine = true
        ellipsize = TextUtils.TruncateAt.END
    }
    protected val body = LinearLayout(activity).apply {
        orientation = LinearLayout.VERTICAL
        setBackgroundColor(activity.getColor(R.color.background))
    }

    init {
        val bar = LinearLayout(activity).apply {
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(12), 0, dp(4), 0)
            addView(titleView, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
            addView(buttons)
        }
        val root = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(activity.getColor(R.color.bar))
            addView(bar)
            addView(body, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, 0, 1f))
            addView(status)
        }
        keepInside(root)
        setContentView(root, ViewGroup.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
    }

    protected fun dp(value: Int) = (value * activity.resources.displayMetrics.density).toInt()

    protected fun button(label: String, action: (View) -> Unit) = Button(activity, null, android.R.attr.borderlessButtonStyle).apply {
        text = label
        isAllCaps = false
        minWidth = 0
        minimumWidth = 0
        setPadding(dp(8), 0, dp(8), 0)
        setTextColor(activity.getColor(R.color.accent))
        setOnClickListener(action)
        buttons.addView(this, LinearLayout.LayoutParams(LinearLayout.LayoutParams.WRAP_CONTENT, dp(48)))
    }
}
