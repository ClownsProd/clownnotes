package org.clwn.clownnotes;

import android.app.Activity;
import android.content.Intent;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.os.Process;

import java.io.File;

/**
 * Opens the app again once its old process has ended. Runs in a process
 * of its own (":restart" in the manifest) and shows nothing.
 */
public class RestartActivity extends Activity {

    static final String EXTRA_PID = "pid";

    /** How long to wait for the old process to end. */
    private static final long WAIT_MS = 5000;
    private static final long POLL_MS = 50;

    private final Handler handler = new Handler(Looper.getMainLooper());
    private long deadline;
    private int oldPid;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        oldPid = getIntent().getIntExtra(EXTRA_PID, -1);
        deadline = System.currentTimeMillis() + WAIT_MS;
        handler.post(this::waitForOldProcess);
    }

    private void waitForOldProcess() {
        boolean alive = oldPid > 0 && new File("/proc/" + oldPid).exists();
        if (alive && System.currentTimeMillis() < deadline) {
            handler.postDelayed(this::waitForOldProcess, POLL_MS);
            return;
        }
        if (alive) {
            Process.killProcess(oldPid);
        }
        // The activity is singleTask: if Android has already opened it
        // again by itself, this only brings it to the front.
        Intent open = new Intent(this, MainActivity.class)
                .setAction(Intent.ACTION_MAIN)
                .addCategory(Intent.CATEGORY_LAUNCHER)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        startActivity(open);
        finish();
        overridePendingTransition(0, 0);
        // Nothing else lives in this process.
        handler.postDelayed(() -> Process.killProcess(Process.myPid()), 500);
    }
}
