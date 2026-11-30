//! Android 媒体库桥接：通过 JNI 查询 MediaStore，列出系统里所有视频。
//! 这是「点开路径就自动桥接文件管理」的实现——不需要 SAF 的
//! startActivityForResult（NativeActivity 收不到 onActivityResult），
//! 直接读系统媒体数据库，把视频以路径形式列在 GUI 里供点选。

use jni::JNIEnv;
use jni::objects::{JObject, JString, JValue};
use jni::sys::{jlong, jobject};
use std::path::PathBuf;
use std::sync::OnceLock;

static JAVA_VM: OnceLock<jni::JavaVM> = OnceLock::new();

/// 在 android_main 里调用，保存 JavaVM 供后续查询使用。
pub fn init(vm: jni::JavaVM) {
    let _ = JAVA_VM.set(vm);
}

/// 一个视频条目。path 是 MediaStore.DATA 列（文件系统路径）；
/// Android 10+ 该列可能为空或不可直接读，此时回退到 content URI。
#[derive(Clone, Debug)]
pub struct MediaVideo {
    pub path: String,
    pub display_name: String,
    pub duration_ms: i64,
    pub size: i64,
}

/// 查询 MediaStore.Video.Media.EXTERNAL_CONTENT_URI，返回所有视频。
/// 不会修改数据库；只读查询。
pub fn list_videos() -> anyhow::Result<Vec<MediaVideo>> {
    let vm = JAVA_VM
        .get()
        .ok_or_else(|| anyhow::anyhow!("JavaVM 未初始化"))?;
    let mut env = vm.attach_current_thread()?;

    // ContentResolver: context.getContentResolver()
    // 通过 NativeActivity 的 activity 对象拿 Context
    let activity = find_native_activity(&mut env)?;
    let resolver = env
        .call_method(
            &activity,
            "getContentResolver",
            "()Landroid/content/ContentResolver;",
            &[],
        )?
        .l()?;

    // MediaStore.Video.Media.EXTERNAL_CONTENT_URI
    let uri_class = env.find_class("android/provider/MediaStore$Video$Media")?;
    let uri = env
        .get_static_field(&uri_class, "EXTERNAL_CONTENT_URI", "Landroid/net/Uri;")?
        .l()?;

    // 列：_id, _display_name, _data, duration, _size
    let columns = ["_id", "_display_name", "_data", "duration", "_size"];
    let mut arr =
        env.new_object_array(columns.len() as i32, "java/lang/String", JObject::null())?;
    for (i, c) in columns.iter().enumerate() {
        let s = env.new_string(*c)?;
        env.set_object_array_element(&mut arr, i as i32, s)?;
    }

    // resolver.query(uri, columns, null, null, "_display_name ASC")
    let sort = env.new_string("_display_name ASC")?;
    let cursor = env.call_method(
        &resolver,
        "query",
        "(Landroid/net/Uri;[Ljava/lang/String;Ljava/lang/String;[Ljava/lang/String;Ljava/lang/String;)Landroid/database/Cursor;",
        &[JValue::Object(&uri), JValue::Object(&arr), JValue::Object(&JObject::null()), JValue::Object(&JObject::null()), JValue::Object(&sort)],
    )?.l()?;
    if cursor.is_null() {
        return Ok(Vec::new());
    }

    // 列索引
    let idx = |env: &mut JNIEnv, name: &str| -> anyhow::Result<i32> {
        let n = env.new_string(name)?;
        Ok(env
            .call_method(
                &cursor,
                "getColumnIndex",
                "(Ljava/lang/String;)I",
                &[JValue::Object(&n)],
            )?
            .i()?)
    };
    let name_i = idx(&mut env, "_display_name")?;
    let data_i = idx(&mut env, "_data")?;
    let dur_i = idx(&mut env, "duration")?;
    let size_i = idx(&mut env, "_size")?;
    let id_i = idx(&mut env, "_id")?;

    let get_str = |env: &mut JNIEnv, i: i32| -> String {
        if i < 0 {
            return String::new();
        }
        match env.call_method(
            &cursor,
            "getString",
            "(I)Ljava/lang/String;",
            &[JValue::Int(i)],
        ) {
            Ok(v) => match v.l() {
                Ok(s) if !s.is_null() => env
                    .get_string(&JString::from(s))
                    .map(|x| x.into())
                    .unwrap_or_default(),
                _ => String::new(),
            },
            Err(_) => String::new(),
        }
    };
    let get_long = |env: &mut JNIEnv, i: i32| -> i64 {
        if i < 0 {
            return 0;
        }
        env.call_method(&cursor, "getLong", "(I)J", &[JValue::Int(i)])
            .ok()
            .and_then(|v| v.j().ok())
            .unwrap_or(0)
    };

    let mut out = Vec::new();
    while env.call_method(&cursor, "moveToNext", "()Z", &[])?.z()? {
        let name = get_str(&mut env, name_i);
        let path = get_str(&mut env, data_i);
        // 没有 _data 时用 content:// URI（mediastore 的 _id 拼出来）
        let path = if path.is_empty() {
            let id = get_long(&mut env, id_i);
            format!("content://media/external/video/media/{id}")
        } else {
            path
        };
        out.push(MediaVideo {
            path,
            display_name: name,
            duration_ms: get_long(&mut env, dur_i),
            size: get_long(&mut env, size_i),
        });
    }
    env.call_method(&cursor, "close", "()V", &[])?;
    Ok(out)
}

/// 找当前 NativeActivity 实例。
/// android_main 拿到的是 AndroidApp，JNI 层没有直接暴露 activity 对象；
/// 但 NativeActivity 在 JNI_OnLoad 时会把 JavaVM 注册进来，
/// 可通过 ActivityThread 的 currentActivity 拿到。
fn find_native_activity<'a>(env: &mut JNIEnv<'a>) -> anyhow::Result<JObject<'a>> {
    // 优先从 android.app.ActivityThread.currentActivityThread().getCurrentActivity()
    let thread_cls = env.find_class("android/app/ActivityThread")?;
    let cur_thread = env
        .call_static_method(
            &thread_cls,
            "currentActivityThread",
            "()Landroid/app/ActivityThread;",
            &[],
        )?
        .l()?;
    let activity = env
        .call_method(
            &cur_thread,
            "getCurrentActivity",
            "()Landroid/app/Activity;",
            &[],
        )?
        .l()?;
    if !activity.is_null() {
        return Ok(activity);
    }
    anyhow::bail!("无法获取 NativeActivity 实例")
}

/// 把 content:// URI 转成可读取的文件系统路径。
/// 对 MediaStore 视频，DATA 列通常已给路径；这里处理只有 URI 的情况：
/// 用 ContentResolver.openFileDescriptor 拿 fd，返回 /proc/self/fd/<fd>。
/// 注意：调用方必须保持 ParcelFileDescriptor 存活，否则 fd 失效。
pub fn uri_to_fd_path(uri: &str) -> anyhow::Result<(PathBuf, jobject)> {
    let vm = JAVA_VM
        .get()
        .ok_or_else(|| anyhow::anyhow!("JavaVM 未初始化"))?;
    let mut env = vm.attach_current_thread()?;
    let activity = find_native_activity(&mut env)?;
    let resolver = env
        .call_method(
            &activity,
            "getContentResolver",
            "()Landroid/content/ContentResolver;",
            &[],
        )?
        .l()?;
    let uri_str = env.new_string(uri)?;
    let uri_cls = env.find_class("android/net/Uri")?;
    let parsed = env
        .call_static_method(
            &uri_cls,
            "parse",
            "(Ljava/lang/String;)Landroid/net/Uri;",
            &[JValue::Object(&uri_str)],
        )?
        .l()?;
    let mode = env.new_string("r")?;
    let pfd = env
        .call_method(
            &resolver,
            "openFileDescriptor",
            "(Landroid/net/Uri;Ljava/lang/String;)Landroid/os/ParcelFileDescriptor;",
            &[JValue::Object(&parsed), JValue::Object(&mode)],
        )?
        .l()?;
    if pfd.is_null() {
        anyhow::bail!("无法打开 content URI: {uri}");
    }
    let fd = env.call_method(&pfd, "getFd", "()I", &[])?.i()?;
    Ok((PathBuf::from(format!("/proc/self/fd/{fd}")), *pfd))
}
