import java.util.Properties
import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("rust")
}

val tauriProperties = Properties().apply {
    val propFile = file("tauri.properties")
    if (propFile.exists()) {
        propFile.inputStream().use { load(it) }
    }
}

// Wry regenerates this client from its own Kotlin template. Compile the app's
// version without changing Cargo's input or the rest of the WebView callbacks.
val wryClient = file("src/main/java/com/harness/mobile/generated/RustWebChromeClient.kt")
val clientSources = layout.buildDirectory.dir("generated/source/webChrome")
val generateWebChromeClient = tasks.register("generateWebChromeClient") {
    mustRunAfter(tasks.matching { it.name.startsWith("rustBuild") })
    inputs.file(wryClient)
    outputs.dir(clientSources)
    doLast {
        val source = wryClient.readText().replace("\r\n", "\n")
        val start = source.lastIndexOf("  /**", source.indexOf("  override fun onJsAlert("))
        val end = source.indexOf("  /**", source.indexOf("  override fun onJsPrompt("))
        val client = source.replaceRange(start, end, """
  override fun onJsAlert(view: WebView, url: String, message: String, result: JsResult): Boolean {
    result.confirm()
    return true
  }

  override fun onJsConfirm(view: WebView, url: String, message: String, result: JsResult): Boolean {
    result.cancel()
    return true
  }

  override fun onJsPrompt(view: WebView, url: String, message: String, defaultValue: String?, result: JsPromptResult): Boolean {
    result.cancel()
    return true
  }

""").replace("import android.app.AlertDialog\n", "")
            .replace("import android.content.DialogInterface\n", "")
            .replace("import android.widget.EditText\n", "")
        clientSources.get().file(wryClient.name).asFile.writeText(client)
    }
}

tasks.withType<org.jetbrains.kotlin.gradle.tasks.KotlinCompile>().configureEach {
    dependsOn(generateWebChromeClient)
    exclude("**/generated/RustWebChromeClient.kt")
}

android {
    compileSdk = 37
    namespace = "com.harness.mobile"
    sourceSets.getByName("main").res.srcDir("../../../icons/android")
    sourceSets.getByName("main").java.srcDir(clientSources.get().asFile)
    defaultConfig {
        applicationId = "com.harness.mobile"
        minSdk = 24
        targetSdk = 37
        versionCode = tauriProperties.getProperty("tauri.android.versionCode").toInt()
        versionName = requireNotNull(tauriProperties.getProperty("tauri.android.versionName"))
    }
    val releaseKey = signingConfigs.create("release") {
        storeFile = System.getenv("HARNESS_ANDROID_KEYSTORE")?.takeIf { it.isNotBlank() }?.let { file(it) }
        storePassword = System.getenv("HARNESS_ANDROID_STORE_PASSWORD")
        keyAlias = System.getenv("HARNESS_ANDROID_KEY_ALIAS")
        keyPassword = System.getenv("HARNESS_ANDROID_KEY_PASSWORD")
    }
    tasks.matching { it.name.startsWith("pre") && it.name.endsWith("ReleaseBuild") }.configureEach {
        doFirst {
            check(releaseKey.storeFile?.isFile == true && !releaseKey.storePassword.isNullOrBlank()
                && !releaseKey.keyAlias.isNullOrBlank() && !releaseKey.keyPassword.isNullOrBlank()) {
                "Missing Android release signing configuration"
            }
        }
    }
    buildTypes {
        getByName("debug") {
            isDebuggable = true
            isJniDebuggable = true
            isMinifyEnabled = false
            packaging {
                jniLibs.keepDebugSymbols.add("**/*.so")
            }
        }
        getByName("release") {
            signingConfig = releaseKey
            isDebuggable = false
            optimization {
               enable = true
            }
            proguardFiles(
                *fileTree(".") {
                  include("**/*.pro")
                  exclude("build/**")
                }.files.toTypedArray()
            )
        }
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_1_8
        targetCompatibility = JavaVersion.VERSION_1_8
    }
    buildFeatures {
        buildConfig = true
    }
}

kotlin {
    compilerOptions {
        jvmTarget = JvmTarget.JVM_1_8
    }
}

rust {
    rootDirRel = "../../.."
}

dependencies {
    testImplementation("junit:junit:4.13.2")
    implementation("com.google.code.gson:gson:2.11.0") { isTransitive = false }
    implementation("com.squareup.okhttp3:okhttp:4.12.0")
    implementation("com.journeyapps:zxing-android-embedded:4.3.0")
    implementation("androidx.webkit:webkit:1.14.0")
    implementation("androidx.appcompat:appcompat:1.7.1")
    implementation("androidx.activity:activity-ktx:1.10.1")
    implementation("com.google.android.material:material:1.12.0")
    implementation("androidx.lifecycle:lifecycle-process:2.10.0")
}

apply(from = file("tauri.build.gradle.kts"))
