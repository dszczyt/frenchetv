use android_activity::AndroidApp;
use frenchetv_core::StreamUrl;
use jni::objects::JValue;

/// Launch PlayerActivity with the given stream URL.
/// ExoPlayer inside PlayerActivity handles playback and Widevine DRM.
pub fn launch_player(app: &AndroidApp, stream: &StreamUrl) {
    let vm = match unsafe { jni::JavaVM::from_raw(app.vm_as_ptr() as *mut _) } {
        Ok(vm) => vm,
        Err(e) => {
            log::error!("JNI: failed to get JavaVM: {}", e);
            return;
        }
    };
    let mut env = match vm.attach_current_thread() {
        Ok(e) => e,
        Err(e) => {
            log::error!("JNI: attach_current_thread failed: {}", e);
            return;
        }
    };
    let activity = unsafe { jni::objects::JObject::from_raw(app.activity_as_ptr() as *mut _) };

    if let Err(e) = do_launch_player(&mut env, &activity, stream) {
        // The jni error alone only says "JavaException"; print the Java-side
        // stacktrace (class not found, activity not in manifest, …) to logcat.
        if matches!(e, jni::errors::Error::JavaException) {
            let _ = env.exception_describe();
            let _ = env.exception_clear();
        }
        log::error!("JNI: launch_player failed: {:?}", e);
    }
}

fn do_launch_player(
    env: &mut jni::JNIEnv,
    activity: &jni::objects::JObject,
    stream: &StreamUrl,
) -> jni::errors::Result<()> {
    let intent_class = env.find_class("android/content/Intent")?;
    // `find_class` on a thread attached from native uses the system class loader,
    // which cannot see app classes (only framework ones like Intent). Load the
    // app's own Activity through the Activity's class loader instead.
    let loader = env
        .call_method(activity, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?
        .l()?;
    let name = env.new_string("com.frenchetv.PlayerActivity")?;
    let player_class: jni::objects::JClass = env
        .call_method(
            &loader,
            "loadClass",
            "(Ljava/lang/String;)Ljava/lang/Class;",
            &[JValue::Object(&name.into())],
        )?
        .l()?
        .into();
    let intent = env.new_object(
        &intent_class,
        "(Landroid/content/Context;Ljava/lang/Class;)V",
        &[
            JValue::Object(activity),
            JValue::Object(&player_class.into()),
        ],
    )?;

    // putExtra("stream_url", url)
    let k = env.new_string("stream_url")?;
    let v = env.new_string(stream.url.as_str())?;
    env.call_method(
        &intent,
        "putExtra",
        "(Ljava/lang/String;Ljava/lang/String;)Landroid/content/Intent;",
        &[JValue::Object(&k.into()), JValue::Object(&v.into())],
    )?;

    // putExtra("auth_header", value) if present
    if let Some(auth) = &stream.auth_header {
        let k2 = env.new_string("auth_header")?;
        let v2 = env.new_string(auth)?;
        env.call_method(
            &intent,
            "putExtra",
            "(Ljava/lang/String;Ljava/lang/String;)Landroid/content/Intent;",
            &[JValue::Object(&k2.into()), JValue::Object(&v2.into())],
        )?;
    }

    // putExtra("license_url", value) + license request headers for DRM
    if let Some(prot) = &stream.protection {
        let k3 = env.new_string("license_url")?;
        let v3 = env.new_string(&prot.la_url)?;
        env.call_method(
            &intent,
            "putExtra",
            "(Ljava/lang/String;Ljava/lang/String;)Landroid/content/Intent;",
            &[JValue::Object(&k3.into()), JValue::Object(&v3.into())],
        )?;
        put_headers(env, &intent, "license_headers", &prot.license_headers)?;
    }

    // Per-request headers (e.g. the Chrome User-Agent Bouygues' DASH needs, without
    // which the manifest fetch is rejected 400). ExoPlayer applies them to the MPD
    // and every media segment.
    put_headers(env, &intent, "req_headers", &stream.headers)?;

    // activity.startActivity(intent)
    env.call_method(
        activity,
        "startActivity",
        "(Landroid/content/Intent;)V",
        &[JValue::Object(&intent)],
    )?;

    Ok(())
}

/// Put a header list as one extra, joined `"k\nv\nk\nv"` (header values never
/// contain newlines). PlayerActivity splits it back into a request-property map.
fn put_headers(
    env: &mut jni::JNIEnv,
    intent: &jni::objects::JObject,
    key: &str,
    headers: &[(String, String)],
) -> jni::errors::Result<()> {
    if headers.is_empty() {
        return Ok(());
    }
    let joined = headers
        .iter()
        .map(|(k, v)| format!("{k}\n{v}"))
        .collect::<Vec<_>>()
        .join("\n");
    let k = env.new_string(key)?;
    let v = env.new_string(&joined)?;
    env.call_method(
        intent,
        "putExtra",
        "(Ljava/lang/String;Ljava/lang/String;)Landroid/content/Intent;",
        &[JValue::Object(&k.into()), JValue::Object(&v.into())],
    )?;
    Ok(())
}
