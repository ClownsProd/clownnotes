//! Android's own screens the app hands things to (`MainActivity.java`).

use gpui_mobile::android::jni as host;
use jni::objects::JValue;

/// Android's share sheet for `text` (a link): Messages, mail, chat apps….
pub fn share_text(text: &str) {
    let outcome = host::with_env(|env| {
        let activity = host::activity(env)?;
        let text = env.new_string(text).map_err(|e| e.to_string())?;
        env.call_method(
            &activity,
            jni::jni_str!("gpuiShareText"),
            jni::jni_sig!("(Ljava/lang/String;)V"),
            &[JValue::Object(&text)],
        )
        .map_err(|e| {
            env.exception_clear();
            e.to_string()
        })?;
        Ok(())
    });
    if let Err(error) = outcome {
        log::warn!("share: {error}");
    }
}
