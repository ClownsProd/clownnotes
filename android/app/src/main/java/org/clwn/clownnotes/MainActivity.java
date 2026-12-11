package org.clwn.clownnotes;

import android.content.ActivityNotFoundException;
import android.content.Intent;
import android.net.Uri;
import android.os.Process;
import android.util.Log;
import android.webkit.MimeTypeMap;
import android.widget.Toast;

import androidx.core.content.FileProvider;

import java.io.File;
import java.util.Locale;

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
 *
 * It also opens the app's own files (an attachment in local notes) with
 * other apps: Android refuses them as file:// addresses.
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

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        if (requestCode == GoogleAuth.REQUEST) {
            GoogleAuth.onResult(resultCode, data);
            return;
        }
        super.onActivityResult(requestCode, resultCode, data);
    }

    /**
     * Android's share sheet for a link (crates/app/src/phone.rs), from the
     * native thread.
     */
    public void gpuiShareText(String text) {
        runOnUiThread(() -> {
            Intent send = new Intent(Intent.ACTION_SEND);
            send.setType("text/plain");
            send.putExtra(Intent.EXTRA_TEXT, text);
            try {
                startActivity(Intent.createChooser(send, null));
            } catch (ActivityNotFoundException e) {
                Toast.makeText(this, "No app on this phone shares links.", Toast.LENGTH_LONG).show();
            }
        });
    }

    /**
     * Opens one of the app's files with an app that shows its kind, giving
     * that app read access to it alone. Called by gpui-mobile's open_url
     * (vendor/gpui-mobile, platform.rs) for file:// addresses, from the
     * native thread.
     */
    public void gpuiOpenFile(String path) {
        runOnUiThread(() -> {
            Uri uri;
            try {
                uri = FileProvider.getUriForFile(this, getPackageName() + ".files", new File(path));
            } catch (IllegalArgumentException e) {
                Log.w("clownnotes", "cannot share " + path, e);
                return;
            }
            String name = new File(path).getName();
            int dot = name.lastIndexOf('.');
            String type = dot < 0 ? null : MimeTypeMap.getSingleton()
                    .getMimeTypeFromExtension(name.substring(dot + 1).toLowerCase(Locale.ROOT));
            Intent view = new Intent(Intent.ACTION_VIEW)
                    .setDataAndType(uri, type != null ? type : "application/octet-stream")
                    .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
            try {
                startActivity(view);
            } catch (ActivityNotFoundException e) {
                Toast.makeText(this, "No app on this phone opens " + name, Toast.LENGTH_LONG).show();
            }
        });
    }
}
