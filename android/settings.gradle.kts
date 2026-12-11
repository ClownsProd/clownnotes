// The Android app: an activity from gpui-mobile that loads the Rust library
// (crates/app, built by cargo-ndk into app/src/main/jniLibs) and runs it.
pluginManagement {
    repositories {
        google()
        mavenCentral()
        gradlePluginPortal()
    }
}

dependencyResolutionManagement {
    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)
    repositories {
        google()
        mavenCentral()
    }
}

rootProject.name = "ClownNotes"
include(":app")
