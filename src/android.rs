//! JNI side of `cz.k4.salamander.Core` (android/app/src/main/java/cz/k4/salamander/Core.kt).

use std::ffi::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use jni::objects::{JClass, JObject, JObjectArray, JString, JValue};
use jni::sys::{jboolean, jstring};
use jni::JNIEnv;

use crate::mobile::{self, Ui};
use crate::ops::ConflictAction;

/// The application runs one job at a time.
static CANCEL: AtomicBool = AtomicBool::new(false);

struct JavaUi<'a, 'local> {
    env: JNIEnv<'local>,
    callback: &'a JObject<'local>,
}

impl JavaUi<'_, '_> {
    fn call(&mut self, name: &str, signature: &str, texts: &[&str], numbers: &[i64]) -> Option<i32> {
        let callback = self.callback;
        // The frame frees the strings; a long job would fill the table of local references.
        let result = self.env.with_local_frame(8, |env| -> jni::errors::Result<i32> {
            let mut objects: Vec<JObject> = Vec::new();
            for text in texts {
                objects.push(env.new_string(text)?.into());
            }
            let mut arguments: Vec<JValue> = objects.iter().map(JValue::Object).collect();
            arguments.extend(numbers.iter().map(|number| JValue::Long(*number)));
            env.call_method(callback, name, signature, &arguments)?.i()
        });
        if result.is_err() {
            // An exception stays pending and is thrown when the job returns to Java.
            CANCEL.store(true, Ordering::Relaxed);
        }
        result.ok()
    }
}

impl Ui for JavaUi<'_, '_> {
    fn progress(&mut self, path: &str, done: u64, total: u64) {
        self.call("progress", "(Ljava/lang/String;JJ)I", &[path], &[done as i64, total as i64]);
    }

    fn conflict(&mut self, source: &str, target: &str) -> ConflictAction {
        match self.call("conflict", "(Ljava/lang/String;Ljava/lang/String;)I", &[source, target], &[]) {
            Some(0) => ConflictAction::Skip,
            Some(1) => ConflictAction::Overwrite,
            Some(2) => ConflictAction::SkipAll,
            Some(3) => ConflictAction::OverwriteAll,
            _ => ConflictAction::Abort,
        }
    }
}

/// Converts the result; a panic becomes a Java exception instead of killing the process.
fn respond<'local>(mut env: JNIEnv<'local>, body: impl FnOnce(&mut JNIEnv<'local>) -> jni::errors::Result<String>) -> jstring {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let text = body(&mut env)?;
        env.new_string(text).map(JString::into_raw)
    }));
    let message = match result {
        Ok(Ok(text)) => return text,
        Ok(Err(error)) => error.to_string(),
        Err(_) => "chyba v knihovně".to_owned(),
    };
    if !env.exception_check().unwrap_or(true) {
        let _ = env.throw_new("java/lang/IllegalStateException", message);
    }
    std::ptr::null_mut()
}

fn string(env: &mut JNIEnv, text: &JString) -> jni::errors::Result<String> {
    Ok(env.get_string(text)?.into())
}

fn paths(env: &mut JNIEnv, array: &JObjectArray) -> jni::errors::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for index in 0..env.get_array_length(array)? {
        let item = JString::from(env.get_object_array_element(array, index)?);
        paths.push(PathBuf::from(string(env, &item)?));
        env.delete_local_ref(item)?;
    }
    Ok(paths)
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_init<'l>(env: JNIEnv<'l>, _: JClass<'l>, temp: JString<'l>) -> jstring {
    respond(env, |env| {
        std::env::set_var("TMPDIR", string(env, &temp)?);
        // Makes libarchive treat names as UTF-8; the initial "C" locale is plain ASCII.
        unsafe { libc::setlocale(libc::LC_CTYPE, b"C.UTF-8\0".as_ptr() as *const c_char) };
        crate::archive::cleanup_temp();
        Ok(env!("CARGO_PKG_VERSION").to_owned())
    })
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_list<'l>(env: JNIEnv<'l>, _: JClass<'l>, path: JString<'l>, hidden: jboolean) -> jstring {
    respond(env, |env| Ok(mobile::list(Path::new(&string(env, &path)?), hidden != 0)))
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_run<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    job: JString<'l>,
    sources: JObjectArray<'l>,
    target: JString<'l>,
    option: JString<'l>,
    callback: JObject<'l>,
) -> jstring {
    respond(env, |env| {
        let (job, target, option) = (string(env, &job)?, string(env, &target)?, string(env, &option)?);
        let sources = paths(env, &sources)?;
        CANCEL.store(false, Ordering::Relaxed);
        let mut ui = JavaUi { env: unsafe { env.unsafe_clone() }, callback: &callback };
        Ok(mobile::run(&job, sources, Path::new(&target), &option, &CANCEL, &mut ui))
    })
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_find<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    root: JString<'l>,
    mask: JString<'l>,
    content: JString<'l>,
    hidden: jboolean,
    callback: JObject<'l>,
) -> jstring {
    respond(env, |env| {
        let (root, mask, content) = (string(env, &root)?, string(env, &mask)?, string(env, &content)?);
        CANCEL.store(false, Ordering::Relaxed);
        let mut ui = JavaUi { env: unsafe { env.unsafe_clone() }, callback: &callback };
        Ok(mobile::find(Path::new(&root), &mask, &content, hidden != 0, &CANCEL, &mut ui))
    })
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_measure<'l>(env: JNIEnv<'l>, _: JClass<'l>, sources: JObjectArray<'l>) -> jstring {
    respond(env, |env| {
        let sources = paths(env, &sources)?;
        CANCEL.store(false, Ordering::Relaxed);
        Ok(mobile::measure(&sources, &CANCEL))
    })
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_cancel<'l>(_: JNIEnv<'l>, _: JClass<'l>) {
    CANCEL.store(true, Ordering::Relaxed);
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_create<'l>(env: JNIEnv<'l>, _: JClass<'l>, path: JString<'l>, directory: jboolean) -> jstring {
    respond(env, |env| Ok(mobile::create(Path::new(&string(env, &path)?), directory != 0)))
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_rename<'l>(env: JNIEnv<'l>, _: JClass<'l>, old: JString<'l>, new: JString<'l>) -> jstring {
    respond(env, |env| {
        let (old, new) = (string(env, &old)?, string(env, &new)?);
        Ok(mobile::rename(Path::new(&old), Path::new(&new)))
    })
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_extractToTemp<'l>(env: JNIEnv<'l>, _: JClass<'l>, path: JString<'l>) -> jstring {
    respond(env, |env| Ok(mobile::extract_to_temp(Path::new(&string(env, &path)?))))
}
