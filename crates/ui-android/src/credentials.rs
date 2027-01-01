//! Encrypted storage for the "remember me" login and for session tokens,
//! bridged to `CredentialStore.kt`.
//!
//! The Kotlin side seals the values with EncryptedSharedPreferences, whose key
//! lives in the AndroidKeyStore.
//!
//! Every call degrades to "nothing stored" rather than failing: a missing
//! keystore entry or an API-21/22 device must not break login. Those older
//! devices cannot encrypt anything here, so their sessions — never passwords —
//! stay in core's plain `sessions.json`, private to the app.

use crate::screens::setup::SavedLogin;
use android_activity::AndroidApp;
use frenchetv_core::session as plain;
use jni::objects::{JObject, JString, JValue, JValueOwned};

const LOGIN_KEY: &str = "login";

/// Run `f` with an attached JNI env and the activity object.
pub(crate) fn with_env<T>(
    app: &AndroidApp,
    what: &str,
    f: impl FnOnce(&mut jni::JNIEnv, &JObject) -> jni::errors::Result<T>,
) -> Option<T> {
    let vm = match unsafe { jni::JavaVM::from_raw(app.vm_as_ptr() as *mut _) } {
        Ok(vm) => vm,
        Err(e) => {
            log::error!("JNI: failed to get JavaVM: {}", e);
            return None;
        }
    };
    let mut env = match vm.attach_current_thread() {
        Ok(e) => e,
        Err(e) => {
            log::error!("JNI: attach_current_thread failed: {}", e);
            return None;
        }
    };
    let activity = unsafe { JObject::from_raw(app.activity_as_ptr() as *mut _) };
    // The UI thread never returns to Java, so without a frame of their own the
    // local references made here would pile up until the VM aborts.
    match env.with_local_frame(16, |env| f(env, &activity)) {
        Ok(v) => Some(v),
        Err(e) => {
            log::error!("JNI: {} failed: {:?}", what, e);
            // A pending Java exception would poison every later JNI call.
            // Describe first — it prints the Java stack trace to logcat, which
            // is the only way to see what actually threw.
            let _ = env.exception_describe();
            let _ = env.exception_clear();
            None
        }
    }
}

const CLASS: &str = "com.frenchetv.CredentialStore";

/// Resolve an application class by name.
///
/// `JNIEnv::find_class` cannot be used here: on a thread attached with
/// `AttachCurrentThread` it resolves against the *system* class loader, whose
/// DexPathList covers only `/system/lib`, so every class from this APK comes
/// back as ClassNotFoundException. Going through the activity's own class
/// loader works from any thread.
pub(crate) fn load_app_class<'a>(
    env: &mut jni::JNIEnv<'a>,
    activity: &JObject,
    name: &str,
) -> jni::errors::Result<jni::objects::JClass<'a>> {
    let activity_class = env.call_method(activity, "getClass", "()Ljava/lang/Class;", &[])?;
    let loader = env.call_method(
        activity_class.l()?,
        "getClassLoader",
        "()Ljava/lang/ClassLoader;",
        &[],
    )?;
    let j_name = env.new_string(name)?;
    let class = env.call_method(
        loader.l()?,
        "loadClass",
        "(Ljava/lang/String;)Ljava/lang/Class;",
        &[JValue::Object(&j_name)],
    )?;
    Ok(class.l()?.into())
}

/// Call `CredentialStore.<method>(context, args...)`, every argument a string.
fn call<'a>(
    env: &mut jni::JNIEnv<'a>,
    activity: &JObject,
    method: &str,
    args: &[&str],
    returns: &str,
) -> jni::errors::Result<JValueOwned<'a>> {
    let class = load_app_class(env, activity, CLASS)?;
    let strings = args
        .iter()
        .map(|s| env.new_string(s))
        .collect::<jni::errors::Result<Vec<_>>>()?;
    let mut values = vec![JValue::Object(activity)];
    values.extend(strings.iter().map(|s| JValue::Object(s)));
    let signature = format!(
        "(Landroid/content/Context;{}){}",
        "Ljava/lang/String;".repeat(args.len()),
        returns
    );
    env.call_static_method(class, method, signature, &values)
}

/// Keys name the account, so a failure is logged without them.
fn put(app: &AndroidApp, key: &str, value: &str) {
    let stored = with_env(app, "put", |env, activity| {
        call(env, activity, "put", &[key, value], "Z")?.z()
    });
    if stored != Some(true) {
        log::warn!("credentials: value could not be stored");
    }
}

fn get(app: &AndroidApp, key: &str) -> Option<String> {
    with_env(app, "get", |env, activity| {
        let out = call(env, activity, "get", &[key], "Ljava/lang/String;")?;
        let s: JString = out.l()?.into();
        let owned: String = env.get_string(&s)?.into();
        Ok(owned)
    })
    .filter(|v| !v.is_empty())
}

fn remove(app: &AndroidApp, key: &str) {
    let removed = with_env(app, "remove", |env, activity| {
        call(env, activity, "remove", &[key], "Z")?.z()
    });
    if removed != Some(true) {
        log::warn!("credentials: value could not be removed");
    }
}

/// Whether the device can encrypt (API 23+); `None` when asking failed.
fn can_encrypt(app: &AndroidApp) -> Option<bool> {
    with_env(app, "isAvailable", |env, activity| {
        call(env, activity, "isAvailable", &[], "Z")?.z()
    })
}

/// True when the device can store credentials at all.
pub fn is_available(app: &AndroidApp) -> bool {
    can_encrypt(app) == Some(true)
}

/// Plain-text sessions are only for a device known to be too old. A failure to
/// find out must not downgrade one that can encrypt.
fn plain_sessions(app: &AndroidApp) -> bool {
    can_encrypt(app) == Some(false)
}

pub fn save_login(app: &AndroidApp, login: &SavedLogin) {
    put(app, LOGIN_KEY, &login.encode());
}

pub fn load_login(app: &AndroidApp) -> Option<SavedLogin> {
    SavedLogin::decode(&get(app, LOGIN_KEY)?)
}

pub fn clear_login(app: &AndroidApp) {
    if is_available(app) {
        remove(app, LOGIN_KEY);
    }
}

fn session_key(account: &str) -> String {
    format!("session:{account}")
}

/// Move sessions written in plain text by earlier versions into the encrypted
/// store. The plain file goes even if storing fails: logging in again is
/// recoverable, a token left readable on disk is not.
pub fn migrate_plain_sessions(app: &AndroidApp) {
    if is_available(app) {
        for (account, token) in plain::take_all() {
            put(app, &session_key(&account), &token);
        }
    }
}

pub fn save_session(app: &AndroidApp, operator: &str, username: &str, token: &str) {
    if plain_sessions(app) {
        plain::save_session(operator, username, token);
    } else {
        let account = plain::account_key(operator, username);
        put(app, &session_key(&account), token);
    }
}

pub fn load_session(app: &AndroidApp, operator: &str, username: &str) -> Option<String> {
    if plain_sessions(app) {
        plain::load_session(operator, username)
    } else {
        let account = plain::account_key(operator, username);
        get(app, &session_key(&account))
    }
}

pub fn clear_session(app: &AndroidApp, operator: &str, username: &str) {
    if plain_sessions(app) {
        plain::clear_session(operator, username);
    } else {
        let account = plain::account_key(operator, username);
        remove(app, &session_key(&account));
    }
}
