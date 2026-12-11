package org.clwn.clownnotes;

import android.content.Intent;
import android.os.Process;

import dev.gpui.mobile.GpuiActivity;

/**
 * The app's activity: gpui-mobile's, plus one thing.
 *
 * GPUI runs once per process, on the thread of the first activity, and
 * cannot start again on another. When the activity ends the app's process
 * ends with it (see android_main in crates/app/src/lib.rs). The manifest
 * declares every configuration change the app follows by itself, but some
 * cannot be declared: on Android 12 and later, new wallpaper colours or a
 * system overlay recreate the activity anyway. Without this the app would
 * close then; with it, it opens again (on the page it showed: the page and
 * the notes were saved when the activity paused).
 */
public class MainActivity extends GpuiActivity {

    @Override
    protected void onDestroy() {
        if (isChangingConfigurations()) {
            Intent restart = new Intent(this, RestartActivity.class)
                    .putExtra(RestartActivity.EXTRA_PID, Process.myPid())
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            startActivity(restart);
        }
        super.onDestroy();
    }
}
