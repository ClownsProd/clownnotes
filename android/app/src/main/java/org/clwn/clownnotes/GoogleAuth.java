package org.clwn.clownnotes;

import android.accounts.Account;
import android.app.Activity;
import android.app.PendingIntent;
import android.content.Intent;
import android.content.IntentSender;

import com.google.android.gms.auth.api.identity.AuthorizationClient;
import com.google.android.gms.auth.api.identity.AuthorizationRequest;
import com.google.android.gms.auth.api.identity.AuthorizationResult;
import com.google.android.gms.auth.api.identity.ClearTokenRequest;
import com.google.android.gms.auth.api.identity.Identity;
import com.google.android.gms.auth.api.identity.RevokeAccessRequest;
import com.google.android.gms.common.ConnectionResult;
import com.google.android.gms.common.GoogleApiAvailability;
import com.google.android.gms.common.api.ApiException;
import com.google.android.gms.common.api.CommonStatusCodes;
import com.google.android.gms.common.api.Scope;
import com.google.android.gms.tasks.Tasks;

import java.util.Collections;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;

/**
 * Google Drive access on Android, for crates/app/src/google_android.rs.
 *
 * Google Play services' Authorization API hands out short-lived access
 * tokens for the drive.file permission (the files this app made, nothing
 * else); there is no refresh token to keep. The Android OAuth client is
 * found by the app's package name and signing key. Every method blocks:
 * call them from a worker thread, never the UI thread.
 */
public final class GoogleAuth {

    /** MainActivity.onActivityResult hands this request's answer back. */
    static final int REQUEST = 0x6d0e;

    private static final List<Scope> SCOPES =
            Collections.singletonList(new Scope("https://www.googleapis.com/auth/drive.file"));

    private static final Object LOCK = new Object();
    private static CompletableFuture<Intent> pending;

    private GoogleAuth() {}

    /**
     * An access token for EMAIL's Drive (any account when empty). With
     * INTERACTIVE, Google's account chooser and consent show when needed;
     * without, needing them is an answer of its own.
     *
     * Returns { token, null }, or { null, error } where error is
     * "sign-in" (Google needs the person), "cancelled", "no-play-services",
     * or a message.
     */
    public static String[] authorize(Activity activity, String email, boolean interactive) {
        try {
            int available = GoogleApiAvailability.getInstance().isGooglePlayServicesAvailable(activity);
            if (available != ConnectionResult.SUCCESS) {
                return fail("no-play-services");
            }
            AuthorizationRequest.Builder request = AuthorizationRequest.builder().setRequestedScopes(SCOPES);
            if (email != null && !email.isEmpty()) {
                request.setAccount(new Account(email, "com.google"));
            }
            AuthorizationClient client = Identity.getAuthorizationClient(activity);
            AuthorizationResult result = Tasks.await(client.authorize(request.build()), 60, TimeUnit.SECONDS);
            if (result.hasResolution()) {
                if (!interactive) {
                    return fail("sign-in");
                }
                Intent data = ask(activity, result.getPendingIntent());
                if (data == null) {
                    return fail("cancelled");
                }
                result = client.getAuthorizationResultFromIntent(data);
            }
            String token = result.getAccessToken();
            return token == null ? fail("Google gave no access token.") : new String[] { token, null };
        } catch (ExecutionException e) {
            return failure(e.getCause());
        } catch (ApiException e) {
            return failure(e);
        } catch (TimeoutException e) {
            return fail("Google Play services did not answer.");
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            return fail("cancelled");
        } catch (RuntimeException e) {
            return fail(String.valueOf(e.getMessage()));
        }
    }

    /** Makes Play services forget a token Google turned down, so the next one is new. */
    public static void clearToken(Activity activity, String token) {
        try {
            ClearTokenRequest request = ClearTokenRequest.builder().setToken(token).build();
            Tasks.await(Identity.getAuthorizationClient(activity).clearToken(request), 30, TimeUnit.SECONDS);
        } catch (Exception e) {
            // The next token may then be the same one; Drive says so again.
        }
    }

    /** Signing out: asks Google to forget this app's access to EMAIL's Drive. */
    public static void revoke(Activity activity, String email) {
        try {
            RevokeAccessRequest request = RevokeAccessRequest.builder()
                    .setAccount(new Account(email, "com.google"))
                    .setScopes(SCOPES)
                    .build();
            Tasks.await(Identity.getAuthorizationClient(activity).revokeAccess(request), 30, TimeUnit.SECONDS);
        } catch (Exception e) {
            // Offline: the access stays until the person removes it in their Google account.
        }
    }

    /** From MainActivity.onActivityResult. */
    static void onResult(int resultCode, Intent data) {
        CompletableFuture<Intent> answer;
        synchronized (LOCK) {
            answer = pending;
            pending = null;
        }
        if (answer != null) {
            answer.complete(resultCode == Activity.RESULT_OK ? data : null);
        }
    }

    /** Shows Google's screens and waits for the person: their answer, or null. */
    private static Intent ask(Activity activity, PendingIntent screens) throws InterruptedException {
        CompletableFuture<Intent> answer = new CompletableFuture<>();
        synchronized (LOCK) {
            if (pending != null) {
                pending.complete(null);
            }
            pending = answer;
        }
        activity.runOnUiThread(() -> {
            try {
                activity.startIntentSenderForResult(screens.getIntentSender(), REQUEST, null, 0, 0, 0);
            } catch (IntentSender.SendIntentException e) {
                answer.complete(null);
            }
        });
        try {
            return answer.get(15, TimeUnit.MINUTES);
        } catch (ExecutionException | TimeoutException e) {
            return null;
        }
    }

    private static String[] failure(Throwable cause) {
        if (cause instanceof ApiException) {
            int status = ((ApiException) cause).getStatusCode();
            if (status == CommonStatusCodes.SIGN_IN_REQUIRED) {
                return fail("sign-in");
            }
            if (status == CommonStatusCodes.CANCELED) {
                return fail("cancelled");
            }
            if (status == CommonStatusCodes.NETWORK_ERROR) {
                return fail("Could not reach Google.");
            }
            return fail("Google sign-in failed (" + CommonStatusCodes.getStatusCodeString(status) + ").");
        }
        return fail(String.valueOf(cause));
    }

    private static String[] fail(String error) {
        return new String[] { null, error };
    }
}
