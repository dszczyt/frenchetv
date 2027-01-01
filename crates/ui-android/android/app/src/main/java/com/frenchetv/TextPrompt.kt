package com.frenchetv

import android.app.Activity
import android.content.Context
import android.text.InputType
import android.util.Log
import android.view.WindowManager
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputMethodManager
import android.widget.EditText
import androidx.appcompat.app.AlertDialog

/**
 * One line of text, typed in a real EditText so the system keyboard works.
 *
 * The egui screen cannot host the system keyboard itself: winit never reads the
 * text GameActivity receives from it. A dialog has its own window, so the
 * keyboard talks to the EditText directly. It is a dialog rather than an
 * activity so that the egui surface underneath stays alive.
 *
 * Rust opens the prompt, then polls for the outcome.
 */
object TextPrompt {
    private const val TAG = "frenchetv"

    /** Null while the prompt is open. */
    @Volatile
    private var result: String? = null

    /** Cancelling yields [initial], so the caller's value does not change. */
    @JvmStatic
    fun open(activity: Activity, title: String, initial: String, secret: Boolean) {
        // Before the hop to the UI thread: a poll must not see an old result.
        result = null
        activity.runOnUiThread {
            try {
                show(activity, title, initial, secret)
            } catch (e: WindowManager.BadTokenException) {
                // The activity is going away. Do not leave the form waiting.
                Log.w(TAG, "TextPrompt could not open: ${e.message}")
                result = initial
            }
        }
    }

    /** The final text, once; null while the prompt is still open. */
    @JvmStatic
    fun take(): String? = result?.also { result = null }

    private fun show(activity: Activity, title: String, initial: String, secret: Boolean) {
        var accepted = initial
        val field = object : EditText(activity) {
            // The Fire TV keyboard ignores an implicit request, which is all
            // SOFT_INPUT_STATE_* makes. An explicit one only counts once the
            // window has focus.
            override fun onWindowFocusChanged(hasWindowFocus: Boolean) {
                super.onWindowFocusChanged(hasWindowFocus)
                if (hasWindowFocus) post {
                    val keyboard =
                        context.getSystemService(Context.INPUT_METHOD_SERVICE) as InputMethodManager
                    keyboard.showSoftInput(this, 0)
                }
            }
        }.apply {
            inputType = InputType.TYPE_CLASS_TEXT or
                if (secret) InputType.TYPE_TEXT_VARIATION_PASSWORD
                else InputType.TYPE_TEXT_VARIATION_EMAIL_ADDRESS
            imeOptions = EditorInfo.IME_ACTION_DONE
            setText(initial)
            setSelection(text.length)
        }
        val dialog = AlertDialog.Builder(activity)
            .setTitle(title)
            .setView(field)
            .setPositiveButton("OK") { _, _ -> accepted = field.text.toString() }
            .setNegativeButton("Annuler", null)
            .setOnDismissListener { result = accepted }
            .create()
        field.setOnEditorActionListener { _, action, _ ->
            // The Fire TV keyboard turns Back into "previous": a cancel here.
            if (action != EditorInfo.IME_ACTION_PREVIOUS) accepted = field.text.toString()
            dialog.dismiss()
            true
        }
        field.requestFocus()
        dialog.show()
    }
}
