package com.harness.mobile

import android.os.Bundle
import android.content.Intent
import android.content.res.Configuration
import android.graphics.Color
import android.view.View
import android.webkit.WebView
import androidx.activity.OnBackPressedCallback
import androidx.activity.enableEdgeToEdge
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat

class MainActivity : TauriActivity() {
  internal val updates by lazy { MobileUpdate(this) }

  override fun onNewIntent(intent: Intent) {
    super.onNewIntent(intent)
    setIntent(intent)
  }

  private fun updateBars() {
    val dark = resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK == Configuration.UI_MODE_NIGHT_YES
    val content = findViewById<View>(android.R.id.content)
    content.setBackgroundColor(if (dark) Color.rgb(16, 16, 16) else Color.WHITE)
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
    updateBars()
    if (savedInstanceState == null) updates.checkForUpdate(manual = false)
  }
}
