//! JNI bridge between Rust (`libfiles`) and `MainActivity.java`.

use std::sync::Mutex;

use android_activity::AndroidApp;
use files_core::ime::ImeState;
use files_core::model::VolumeInfo;
use holo_platform::jni_util::with_activity;
use holo_platform::waker;
use jni::objects::{JByteArray, JClass, JString, JValue};
use jni::sys::{jint, jlong};
use jni::{EnvUnowned, jni_sig, jni_str};

use crate::vault_mgr;

#[derive(Debug)]
pub enum VaultBioResult {
    Cancelled(String),
    Enrolled,
    Unlocked([u8; 32]),
    UsePassword(String),
}

static LATEST_TEXT: Mutex<Option<ImeState>> = Mutex::new(None);
static IME_ACTION: Mutex<bool> = Mutex::new(false);
static TRIM_LEVEL: Mutex<Option<i32>> = Mutex::new(None);
static INSETS: Mutex<Option<[i32; 4]>> = Mutex::new(None);
static OAUTH_URI: Mutex<Option<String>> = Mutex::new(None);
static BACK_PRESSED: Mutex<bool> = Mutex::new(false);
static VAULT_BIO: Mutex<Option<VaultBioResult>> = Mutex::new(None);

pub fn init(app: &AndroidApp) {
    waker::init(app);
}

pub fn wake() {
    waker::wake();
}

pub fn take_text() -> Option<ImeState> {
    LATEST_TEXT.lock().unwrap().take()
}

pub fn take_action() -> bool {
    std::mem::take(&mut *IME_ACTION.lock().unwrap())
}

pub fn take_trim() -> Option<i32> {
    TRIM_LEVEL.lock().unwrap().take()
}

pub fn bar_insets() -> Option<[i32; 4]> {
    *INSETS.lock().unwrap()
}

pub fn take_oauth_callback() -> Option<String> {
    OAUTH_URI.lock().unwrap().take()
}

pub fn take_back() -> bool {
    std::mem::take(&mut *BACK_PRESSED.lock().unwrap())
}

pub fn take_vault_bio() -> Option<VaultBioResult> {
    VAULT_BIO.lock().unwrap().take()
}

pub fn set_secure_screen(app: &AndroidApp, secure: bool) {
    let _ = with_activity(app, |env, act| {
        env.call_method(act, jni_str!("setSecureScreen"), jni_sig!("(Z)V"), &[JValue::Bool(secure)])?;
        Ok(())
    });
}

pub fn is_biometric_prompt_active(app: &AndroidApp) -> bool {
    with_activity(app, |env, act| {
        env.call_method(act, jni_str!("isBiometricPromptActive"), jni_sig!("()Z"), &[])?.z()
    })
    .unwrap_or(false)
}

pub fn can_use_biometrics(app: &AndroidApp) -> bool {
    with_activity(app, |env, act| {
        env.call_method(act, jni_str!("canUseBiometrics"), jni_sig!("()Z"), &[])?.z()
    })
    .unwrap_or(false)
}

pub fn has_vault_biometric(app: &AndroidApp) -> bool {
    with_activity(app, |env, act| {
        env.call_method(act, jni_str!("hasVaultBiometric"), jni_sig!("()Z"), &[])?.z()
    })
    .unwrap_or(false)
}

pub fn enroll_vault_biometric(app: &AndroidApp, key32: &[u8; 32]) {
    let _ = with_activity(app, |env, act| {
        let arr = env.byte_array_from_slice(key32)?;
        env.call_method(act, jni_str!("enrollVaultBiometric"), jni_sig!("([B)V"), &[JValue::Object(&arr)])?;
        Ok(())
    });
}

pub fn unlock_vault_biometric(app: &AndroidApp) {
    let _ = with_activity(app, |env, act| {
        env.call_method(act, jni_str!("unlockVaultBiometric"), jni_sig!("()V"), &[])?;
        Ok(())
    });
}

pub fn open_vault_url(app: &AndroidApp, url: &str, mime: &str) -> bool {
    with_activity(app, |env, act| {
        let u = env.new_string(url)?;
        let m = env.new_string(mime)?;
        env.call_method(
            act,
            jni_str!("openVaultUrl"),
            jni_sig!("(Ljava/lang/String;Ljava/lang/String;)Z"),
            &[JValue::Object(&u), JValue::Object(&m)],
        )?
        .z()
    })
    .unwrap_or(false)
}

pub fn open_vault_pipe(app: &AndroidApp, vault_id: &str, name: &str, mime: &str) -> bool {
    with_activity(app, |env, act| {
        let id = env.new_string(vault_id)?;
        let n = env.new_string(name)?;
        let m = env.new_string(mime)?;
        env.call_method(
            act,
            jni_str!("openVaultPipe"),
            jni_sig!("(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Z"),
            &[JValue::Object(&id), JValue::Object(&n), JValue::Object(&m)],
        )?
        .z()
    })
    .unwrap_or(false)
}

pub fn show_keyboard(app: &AndroidApp, show: bool) {
    let _ = with_activity(app, |env, act| {
        env.call_method(act, jni_str!("showKeyboard"), jni_sig!("(Z)V"), &[JValue::Bool(show)])?;
        Ok(())
    });
}

pub fn set_text(app: &AndroidApp, text: &str) {
    let _ = with_activity(app, |env, act| {
        let s = env.new_string(text)?;
        env.call_method(act, jni_str!("setText"), jni_sig!("(Ljava/lang/String;)V"), &[JValue::Object(&s)])?;
        Ok(())
    });
}

pub fn clear_text(app: &AndroidApp) {
    let _ = with_activity(app, |env, act| {
        env.call_method(act, jni_str!("clearText"), jni_sig!("()V"), &[])?;
        Ok(())
    });
}

pub fn buzz(app: &AndroidApp) {
    let _ = with_activity(app, |env, act| {
        env.call_method(act, jni_str!("buzz"), jni_sig!("()V"), &[])?;
        Ok(())
    });
}

pub fn has_storage_permission(app: &AndroidApp) -> bool {
    with_activity(app, |env, act| {
        env.call_method(act, jni_str!("hasStoragePermission"), jni_sig!("()Z"), &[])?.z()
    })
    .unwrap_or(false)
}

pub fn request_storage_permission(app: &AndroidApp) {
    let _ = with_activity(app, |env, act| {
        env.call_method(act, jni_str!("requestStoragePermission"), jni_sig!("()V"), &[])?;
        Ok(())
    });
}

pub fn storage_volumes(app: &AndroidApp) -> Vec<VolumeInfo> {
    let raw = with_activity(app, |env, act| {
        let obj = env.call_method(act, jni_str!("storageVolumes"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
        let s = env.cast_local::<JString>(obj)?;
        Ok(String::from(s.mutf8_chars(env)?))
    })
    .unwrap_or_default();

    let mut out = Vec::new();
    for line in raw.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() >= 6 {
            out.push(VolumeInfo {
                id: parts[0].to_string(),
                name: parts[1].to_string(),
                root_path: parts[2].to_string(),
                used_bytes: parts[3].parse().unwrap_or(0),
                total_bytes: parts[4].parse().unwrap_or(0),
                removable: parts[5] == "1",
            });
        }
    }
    if out.is_empty() {
        out.push(VolumeInfo {
            id: "internal".into(),
            name: "Internal Storage".into(),
            root_path: "/storage/emulated/0".into(),
            used_bytes: 0,
            total_bytes: 0,
            removable: false,
        });
    }
    out
}

pub fn open_file(app: &AndroidApp, path: &str) -> bool {
    with_activity(app, |env, act| {
        let s = env.new_string(path)?;
        env.call_method(act, jni_str!("openFile"), jni_sig!("(Ljava/lang/String;)Z"), &[JValue::Object(&s)])?.z()
    })
    .unwrap_or(false)
}

pub fn share_files(app: &AndroidApp, paths: &[String]) -> bool {
    let joined = paths.join("\n");
    with_activity(app, |env, act| {
        let s = env.new_string(&joined)?;
        env.call_method(act, jni_str!("shareFiles"), jni_sig!("(Ljava/lang/String;)Z"), &[JValue::Object(&s)])?.z()
    })
    .unwrap_or(false)
}

#[allow(dead_code)]
pub fn open_url(app: &AndroidApp, url: &str) {
    let _ = with_activity(app, |env, act| {
        let s = env.new_string(url)?;
        env.call_method(act, jni_str!("openUrl"), jni_sig!("(Ljava/lang/String;)V"), &[JValue::Object(&s)])?;
        Ok(())
    });
}

pub fn video_thumbnail(app: &AndroidApp, path: &str, size: u32) -> Option<Vec<u8>> {
    with_activity(app, |env, act| {
        let s = env.new_string(path)?;
        let obj = env
            .call_method(
                act,
                jni_str!("videoThumbnail"),
                jni_sig!("(Ljava/lang/String;I)[B"),
                &[JValue::Object(&s), JValue::Int(size as i32)],
            )?
            .l()?;
        if obj.is_null() {
            return Ok(None);
        }
        let arr = env.cast_local::<JByteArray>(obj)?;
        let bytes = env.convert_byte_array(&arr)?;
        Ok(Some(bytes))
    })
    .ok()
    .flatten()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_filesrs_app_MainActivity_onText<'l>(
    mut unowned_env: EnvUnowned<'l>,
    _class: JClass<'l>,
    text: JString<'l>,
    sel_start: jint,
    sel_end: jint,
    comp_start: jint,
    comp_end: jint,
) {
    let outcome = unowned_env.with_env(|env| -> jni::errors::Result<()> {
        let text: String = text.mutf8_chars(env)?.into();
        *LATEST_TEXT.lock().unwrap() = Some(ImeState::from_java(&text, sel_start, sel_end, comp_start, comp_end));
        Ok(())
    });
    outcome.resolve::<jni::errors::LogErrorAndDefault>();
    wake();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_filesrs_app_MainActivity_onAction<'l>(_env: EnvUnowned<'l>, _class: JClass<'l>) {
    *IME_ACTION.lock().unwrap() = true;
    wake();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_filesrs_app_MainActivity_onTrim<'l>(_env: EnvUnowned<'l>, _class: JClass<'l>, level: jint) {
    let mut t = TRIM_LEVEL.lock().unwrap();
    *t = Some(t.map_or(level, |old| old.max(level)));
    drop(t);
    wake();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_filesrs_app_MainActivity_onInsets<'l>(
    _env: EnvUnowned<'l>,
    _class: JClass<'l>,
    top: jint,
    bottom: jint,
    left: jint,
    right: jint,
) {
    *INSETS.lock().unwrap() = Some([top, bottom, left, right]);
    wake();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_filesrs_app_MainActivity_onOAuthCallback<'l>(
    mut unowned_env: EnvUnowned<'l>,
    _class: JClass<'l>,
    uri: JString<'l>,
) {
    let outcome = unowned_env.with_env(|env| -> jni::errors::Result<()> {
        let uri: String = uri.mutf8_chars(env)?.into();
        *OAUTH_URI.lock().unwrap() = Some(uri);
        Ok(())
    });
    outcome.resolve::<jni::errors::LogErrorAndDefault>();
    wake();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_filesrs_app_MainActivity_onBack<'l>(_env: EnvUnowned<'l>, _class: JClass<'l>) {
    *BACK_PRESSED.lock().unwrap() = true;
    wake();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_filesrs_app_MainActivity_onVaultBioResult<'l>(
    mut unowned_env: EnvUnowned<'l>,
    _class: JClass<'l>,
    kind: jint,
    key_arr: JByteArray<'l>,
    msg: JString<'l>,
) {
    let outcome = unowned_env.with_env(|env| -> jni::errors::Result<()> {
        let text: String = if msg.is_null() {
            String::new()
        } else {
            msg.mutf8_chars(env)?.into()
        };
        let res = match kind {
            1 => VaultBioResult::Enrolled,
            2 if !key_arr.is_null() => {
                let bytes = env.convert_byte_array(&key_arr)?;
                if bytes.len() == 32 {
                    let mut arr = [0u8; 32];
                    arr.copy_from_slice(&bytes);
                    VaultBioResult::Unlocked(arr)
                } else {
                    VaultBioResult::UsePassword("Invalid biometric key".into())
                }
            }
            3 => VaultBioResult::UsePassword(text),
            _ => VaultBioResult::Cancelled(text),
        };
        *VAULT_BIO.lock().unwrap() = Some(res);
        Ok(())
    });
    outcome.resolve::<jni::errors::LogErrorAndDefault>();
    wake();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_filesrs_app_LocalFileProvider_nativeVaultEntrySize<'l>(
    mut unowned_env: EnvUnowned<'l>,
    _class: JClass<'l>,
    id: JString<'l>,
) -> jlong {
    let outcome = unowned_env.with_env(|env| -> jni::errors::Result<jlong> {
        let s: String = id.mutf8_chars(env)?.into();
        Ok(vault_mgr::entry_size(&s))
    });
    outcome.resolve::<jni::errors::LogErrorAndDefault>()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_filesrs_app_LocalFileProvider_nativeStreamVaultToFd<'l>(
    mut unowned_env: EnvUnowned<'l>,
    _class: JClass<'l>,
    id: JString<'l>,
    write_fd: jint,
) {
    let outcome = unowned_env.with_env(|env| -> jni::errors::Result<()> {
        let s: String = id.mutf8_chars(env)?.into();
        vault_mgr::stream_to_pipe_fd(&s, write_fd);
        Ok(())
    });
    outcome.resolve::<jni::errors::LogErrorAndDefault>();
}
