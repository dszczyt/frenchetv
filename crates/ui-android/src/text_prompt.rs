//! Text entry with the system keyboard, bridged to `TextPrompt.kt`.
//!
//! The text may be a password: never log it.

use crate::credentials::{load_app_class, with_env};
use android_activity::AndroidApp;
use jni::objects::{JString, JValue};

const CLASS: &str = "com.frenchetv.TextPrompt";

pub enum Poll {
    Open,
    /// The final text. Equal to the initial one when the user cancelled.
    Closed(String),
    /// The prompt cannot be reached; stop waiting for it.
    Failed,
}

/// False when the prompt could not be requested, so there is nothing to poll.
pub fn open(app: &AndroidApp, title: &str, initial: &str, secret: bool) -> bool {
    with_env(app, "TextPrompt.open", |env, activity| {
        let class = load_app_class(env, activity, CLASS)?;
        let j_title = env.new_string(title)?;
        let j_initial = env.new_string(initial)?;
        env.call_static_method(
            class,
            "open",
            "(Landroid/app/Activity;Ljava/lang/String;Ljava/lang/String;Z)V",
            &[
                JValue::Object(activity),
                JValue::Object(&j_title),
                JValue::Object(&j_initial),
                JValue::Bool(secret.into()),
            ],
        )?;
        Ok(())
    })
    .is_some()
}

pub fn poll(app: &AndroidApp) -> Poll {
    with_env(app, "TextPrompt.take", |env, activity| {
        let class = load_app_class(env, activity, CLASS)?;
        let text: JString = env
            .call_static_method(class, "take", "()Ljava/lang/String;", &[])?
            .l()?
            .into();
        if text.is_null() {
            return Ok(Poll::Open);
        }
        let text: String = env.get_string(&text)?.into();
        Ok(Poll::Closed(text))
    })
    .unwrap_or(Poll::Failed)
}
