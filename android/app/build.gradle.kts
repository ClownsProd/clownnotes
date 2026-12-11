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
        versionCode = 1
        versionName = "0.1.0"
        // The library NativeActivity loads: libclown_app.so.
        manifestPlaceholders["nativeLibraryName"] = "clown_app"
    }

    buildTypes {
        release {
            isMinifyEnabled = false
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
}
