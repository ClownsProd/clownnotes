// Build the Rust library first (scripts/build-android.sh does both steps):
//   cargo ndk -t arm64-v8a -o android/app/src/main/jniLibs build -p clown-app --lib
plugins {
    id("com.android.application")
}

android {
    namespace = "org.clwn.clownnotes"
    compileSdk = 35

    defaultConfig {
        applicationId = "org.clwn.clownnotes"
        // Android 10 and newer.
        minSdk = 29
        targetSdk = 35
        // CI sets both: the run number (each APK installs over the last) and
        // the tag's version.
        versionCode = System.getenv("ANDROID_VERSION_CODE")?.toIntOrNull() ?: 1
        versionName = System.getenv("ANDROID_VERSION_NAME") ?: "0.1.0"
        // The library NativeActivity loads: libclown_app.so.
        manifestPlaceholders["nativeLibraryName"] = "clown_app"
    }

    // The release key, when the build has it (CI decodes it from the
    // repository secrets; see .github/workflows/android.yml). Debug builds
    // are signed with it too, so a newer APK from CI installs over the one
    // on the phone and keeps its notes; without it each CI machine's own
    // debug key would make the phone refuse the update.
    val keystore = System.getenv("ANDROID_KEYSTORE_FILE")?.let(::file)?.takeIf { it.exists() }
    signingConfigs {
        if (keystore != null) {
            create("clownnotes") {
                storeFile = keystore
                storePassword = System.getenv("ANDROID_KEYSTORE_PASSWORD")
                keyAlias = System.getenv("ANDROID_KEY_ALIAS")
                keyPassword = System.getenv("ANDROID_KEY_PASSWORD")
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            signingConfigs.findByName("clownnotes")?.let { signingConfig = it }
        }
        debug {
            signingConfigs.findByName("clownnotes")?.let { signingConfig = it }
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    // gpui-mobile's Java side ships with the crate: its shared activity
    // classes and the folders of the packages the app turns on.
    sourceSets {
        getByName("main") {
            val crate = file("../../vendor/gpui-mobile/src")
            java.srcDir(File(crate, "android/java"))
            java.srcDir(File(crate, "packages/clipboard/java"))
        }
    }

    lint {
        abortOnError = false
        checkReleaseBuilds = false
    }
}

dependencies {
    // GpuiActivity holds the splash screen until the native side is ready.
    implementation("androidx.core:core-splashscreen:1.0.1")
    // FileProvider: MainActivity hands the app's files to other apps.
    implementation("androidx.core:core:1.13.1")
    // Google Drive: access tokens from Google Play services (GoogleAuth).
    implementation("com.google.android.gms:play-services-auth:21.6.0")
}
