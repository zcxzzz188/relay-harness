package com.harness.mobile

import android.os.Bundle
import android.content.Intent
import android.content.res.Configuration
import android.graphics.Color
import android.view.View
import android.view.Gravity
import android.widget.Button
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import androidx.activity.addCallback
import android.webkit.WebView
import androidx.activity.OnBackPressedCallback
import androidx.activity.enableEdgeToEdge
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat

class MainActivity : TauriActivity() {
  internal val updates by lazy { MobileUpdate(this) }
  private var alertView: WebView? = null

  // Part of the activity content. Only the two buttons consume their taps.
  internal fun showChoice(text: String, action: String, onCancel: () -> Unit, onAccept: () -> Unit): () -> Unit {
    val root = findViewById<FrameLayout>(android.R.id.content)
    val panel = LinearLayout(this).apply {
      orientation = LinearLayout.VERTICAL
      setBackgroundColor(Color.rgb(40, 40, 40))
      isClickable = true
      val pad = (14 * resources.displayMetrics.density).toInt()
      setPadding(pad, pad, pad, 0)
    }
    panel.addView(TextView(this).apply {
      this.text = text
      setTextColor(Color.WHITE)
      maxHeight = resources.displayMetrics.heightPixels / 3
      movementMethod = android.text.method.ScrollingMovementMethod()
    })
    val buttons = LinearLayout(this).apply { gravity = Gravity.END }
    panel.addView(buttons)
    val back = onBackPressedDispatcher.addCallback(this) {
      remove()
      root.removeView(panel)
      onCancel()
    }
    fun button(label: String, run: () -> Unit) {
      buttons.addView(Button(this).apply {
        this.text = label
        setOnClickListener {
          back.remove()
          root.removeView(panel)
          run()
        }
      })
    }
    button("取消", onCancel)
    button(action, onAccept)
    root.addView(panel, FrameLayout.LayoutParams(-1, -2, Gravity.TOP))
    return { back.handleOnBackPressed() }
  }

  internal fun networkChanged() {
    alertView?.evaluateJavascript("window.dispatchEvent(new Event('harness-network'))", null)
  }

  private fun acceptClick(intent: Intent) {
    if (TaskAlerts.enqueue(intent)) {
      alertView?.evaluateJavascript("window.dispatchEvent(new Event('harness-alert-click'))", null)
    }
  }

  override fun onNewIntent(intent: Intent) {
    super.onNewIntent(intent)
    acceptClick(intent)
  }

  private fun updateBars() {
    val dark = resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK == Configuration.UI_MODE_NIGHT_YES
    val content = findViewById<View>(android.R.id.content)
    // Match --bg-canvas behind the edge-to-edge system bars.
    content.setBackgroundColor(if (dark) Color.rgb(20, 23, 28) else Color.rgb(245, 246, 248))
    WindowCompat.getInsetsController(window, content).apply {
      isAppearanceLightStatusBars = !dark
      isAppearanceLightNavigationBars = !dark
    }
  }

  override fun onConfigurationChanged(newConfig: Configuration) {
    super.onConfigurationChanged(newConfig)
    updateBars()
  }

  override fun onWebViewCreate(webView: WebView) {
    super.onWebViewCreate(webView)
    alertView = webView
    val content = findViewById<View>(android.R.id.content)
    var keyboard: Boolean? = null
    ViewCompat.setOnApplyWindowInsetsListener(content) { view, insets ->
      val ime = WindowInsetsCompat.Type.ime()
      val safe = insets.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout() or ime)
      view.setPadding(safe.left, safe.top, safe.right, safe.bottom)
      // Android can report a visible IME with zero height for a hardware keyboard.
      val visible = insets.isVisible(ime) &&
        insets.getInsets(ime).bottom > insets.getInsets(WindowInsetsCompat.Type.navigationBars()).bottom
      if (keyboard != visible) {
        keyboard = visible
        webView.evaluateJavascript("document.documentElement.dataset.ime='$visible'", null)
      }
      WindowInsetsCompat.CONSUMED
    }
    ViewCompat.requestApplyInsets(content)
    onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
      override fun handleOnBackPressed() {
        webView.evaluateJavascript("window.dispatchEvent(new Event('harness-back',{cancelable:true}))") { unhandled ->
          if (unhandled == "true" && !isFinishing && !isDestroyed) moveTaskToBack(true)
        }
      }
    })
  }

  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)
    if (intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY == 0) {
      acceptClick(intent)
    }
    updateBars()
    if (savedInstanceState == null) updates.checkForUpdate(manual = false)
  }
}
