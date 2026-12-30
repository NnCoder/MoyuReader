package com.cxt13.reader3

import android.content.ActivityNotFoundException
import android.content.Intent
import android.graphics.Color
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.util.Log
import android.view.View
import android.webkit.JavascriptInterface
import android.webkit.WebView
import android.widget.Toast
import androidx.activity.SystemBarStyle
import androidx.activity.enableEdgeToEdge
import androidx.core.content.FileProvider
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import java.io.File

class AndroidUpdaterBridge(private val activity: MainActivity) {
  @JavascriptInterface
  fun installApk(path: String): Boolean {
    return try {
      val srcFile = File(path)
      if (!srcFile.exists() || !srcFile.isFile) {
        activity.showUpdateToast("未找到下载的 APK 安装包，请重试下载。")
        return false
      }
      // Tauri 的 app_data_dir() 在 Android 上通常是应用根目录 /data/user/0/<pkg>，
      // 不在 file_paths.xml 的 <files-path>/<cache-path> 内，直接传给 FileProvider 会抛
      // IllegalArgumentException 导致主线程崩溃退出。先在后台线程拷贝到 cacheDir/updates/。
      val updatesDir = File(activity.cacheDir, "updates")
      if (!updatesDir.exists()) {
        updatesDir.mkdirs()
      }
      val stagedFile = File(updatesDir, "update.apk")
      if (srcFile.canonicalPath != stagedFile.canonicalPath) {
        srcFile.copyTo(stagedFile, overwrite = true)
      }
      activity.runOnUiThread {
        activity.requestOrLaunchApkInstall(stagedFile)
      }
      true
    } catch (e: Throwable) {
      Log.e("MoyuUpdater", "准备安装 APK 失败: $path", e)
      activity.showUpdateToast("准备安装包失败：${e.message ?: e.javaClass.simpleName}")
      false
    }
  }
}

class MainActivity : TauriActivity() {
  @Volatile
  private var pendingApkFile: File? = null

  internal fun showUpdateToast(message: String) {
    runOnUiThread {
      Toast.makeText(this, message, Toast.LENGTH_LONG).show()
    }
  }

  internal fun requestOrLaunchApkInstall(apkFile: File) {
    try {
      if (!apkFile.exists() || !apkFile.isFile) {
        showUpdateToast("安装包已失效，请重新下载。")
        return
      }
      if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O &&
        !packageManager.canRequestPackageInstalls()
      ) {
        pendingApkFile = apkFile
        Toast.makeText(
          this,
          "请允许安装未知应用，返回后将自动继续安装",
          Toast.LENGTH_LONG
        ).show()
        val permIntent = Intent(
          Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
          Uri.parse("package:$packageName")
        ).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        startActivity(permIntent)
        return
      }
      launchApkInstaller(apkFile)
    } catch (e: Throwable) {
      Log.e("MoyuUpdater", "请求安装 APK 失败", e)
      showUpdateToast("拉起系统安装器失败：${e.message ?: e.javaClass.simpleName}")
    }
  }

  private fun launchApkInstaller(apkFile: File) {
    try {
      val uri = FileProvider.getUriForFile(
        this,
        "$packageName.fileprovider",
        apkFile
      )
      val intent = Intent(Intent.ACTION_VIEW).apply {
        setDataAndType(uri, "application/vnd.android.package-archive")
        addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
      }
      startActivity(intent)
    } catch (e: ActivityNotFoundException) {
      Log.e("MoyuUpdater", "未找到系统安装器", e)
      showUpdateToast("未找到可用的系统安装包程序")
    } catch (e: Throwable) {
      Log.e("MoyuUpdater", "启动系统安装器失败", e)
      showUpdateToast("拉起系统安装器失败：${e.message ?: e.javaClass.simpleName}")
    }
  }

  override fun onResume() {
    super.onResume()
    val pending = pendingApkFile ?: return
    pendingApkFile = null
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O ||
      packageManager.canRequestPackageInstalls()
    ) {
      launchApkInstaller(pending)
    } else {
      showUpdateToast("未授予安装未知应用权限，已取消安装")
    }
  }

  override fun onWebViewCreate(webView: WebView) {
    super.onWebViewCreate(webView)
    webView.addJavascriptInterface(AndroidUpdaterBridge(this), "MoyuAndroidUpdater")
  }

  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge(
      statusBarStyle = SystemBarStyle.light(Color.WHITE, Color.WHITE),
      navigationBarStyle = SystemBarStyle.light(Color.WHITE, Color.WHITE)
    )
    super.onCreate(savedInstanceState)
    val content = findViewById<View>(android.R.id.content)
    content.setBackgroundColor(Color.WHITE)
    ViewCompat.setOnApplyWindowInsetsListener(content) { view, windowInsets ->
      val insets = windowInsets.getInsets(
        WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.ime()
      )
      view.setPadding(insets.left, insets.top, insets.right, insets.bottom)
      WindowInsetsCompat.CONSUMED
    }
  }
}
