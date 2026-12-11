//! Google Drive access on Android: Google Play services hands out access
//! tokens (`GoogleAuth.java` in the Android project) instead of the desktop
//! app's browser sign-in and refresh token. Every call blocks on Java: make
//! them from a worker thread.

use gpui_mobile::android::jni as host;
use jni::objects::{JObject, JObjectArray, JValue};

/// Why no token came.
#[derive(Debug, PartialEq)]
pub enum Failure {
    /// Google needs the person (first sign-in, or access was removed).
    NeedsSignIn,
    /// The person closed Google's screens.
    Cancelled,
    NoPlayServices,
    Other(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::NeedsSignIn => f.write_str("Google needs you to sign in again."),
            Failure::Cancelled => f.write_str("The Google sign-in was cancelled."),
            Failure::NoPlayServices => {
                f.write_str("Google Drive needs Google Play services, which this device does not have.")
            }
            Failure::Other(message) => f.write_str(message),
        }
    }
}

const CLASS: &str = "org.clwn.clownnotes.GoogleAuth";

/// An access token for `email`'s Drive (any account Google offers when
/// `None`). `interactive` lets Google show its account chooser and consent.
pub fn authorize(email: Option<&str>, interactive: bool) -> Result<String, Failure> {
    let answer = host::with_env(|env| {
        let activity = host::activity(env)?;
        let class = host::find_app_class(env, CLASS)?;
        let email = match email {
            Some(email) => JObject::from(env.new_string(email).map_err(|e| e.to_string())?),
            None => JObject::null(),
        };
        let result = env
            .call_static_method(
                &class,
                jni::jni_str!("authorize"),
                jni::jni_sig!("(Landroid/app/Activity;Ljava/lang/String;Z)[Ljava/lang/String;"),
                &[JValue::Object(&activity), JValue::Object(&email), JValue::Bool(interactive)],
            )
            .and_then(|value| value.l())
            .map_err(|e| {
                env.exception_clear();
                e.to_string()
            })?;
        let array = unsafe { JObjectArray::<JObject>::from_raw(env, result.as_raw()) };
        let mut parts = Vec::with_capacity(2);
        for index in 0..2 {
            let part: JObject = array.get_element(env, index).map_err(|e| e.to_string())?;
            parts.push((!part.is_null()).then(|| host::get_string(env, &part)));
        }
        Ok((parts[0].take(), parts[1].take()))
    });
    match answer {
        Ok((Some(token), _)) => Ok(token),
        Ok((None, error)) => Err(match error.as_deref() {
            Some("sign-in") => Failure::NeedsSignIn,
            Some("cancelled") => Failure::Cancelled,
            Some("no-play-services") => Failure::NoPlayServices,
            Some(message) => Failure::Other(message.to_owned()),
            None => Failure::Other("Google gave no answer.".into()),
        }),
        Err(error) => Err(Failure::Other(error)),
    }
}

/// Makes Play services forget a token Drive turned down.
pub fn clear_token(token: &str) {
    call_void("clearToken", token);
}

/// Signing out: asks Google to forget this app's access to `email`'s Drive.
pub fn revoke(email: &str) {
    call_void("revoke", email);
}

fn call_void(method: &'static str, text: &str) {
    let outcome = host::with_env(|env| {
        let activity = host::activity(env)?;
        let class = host::find_app_class(env, CLASS)?;
        let text = env.new_string(text).map_err(|e| e.to_string())?;
        let name = match method {
            "clearToken" => jni::jni_str!("clearToken"),
            _ => jni::jni_str!("revoke"),
        };
        env.call_static_method(
            &class,
            name,
            jni::jni_sig!("(Landroid/app/Activity;Ljava/lang/String;)V"),
            &[JValue::Object(&activity), JValue::Object(&text)],
        )
        .map_err(|e| {
            env.exception_clear();
            e.to_string()
        })?;
        Ok(())
    });
    if let Err(error) = outcome {
        log::warn!("GoogleAuth.{method}: {error}");
    }
}
