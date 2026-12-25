//! JNI side of `cz.k4.salamander.Core` (android/app/src/main/java/cz/k4/salamander/Core.kt).

use std::ffi::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use std::fs;
use std::io::Write;
use std::sync::Arc;

use jni::objects::{GlobalRef, JByteArray, JClass, JObject, JObjectArray, JString, JValue};
use jni::sys::{jboolean, jfloat, jstring};
use jni::{JNIEnv, JavaVM};

use crate::drive::servers::{Answer, Prompts, Question};
use crate::drive::http::{Header, Http, Request, Response};
use crate::drive::{self, Drives, Endpoints, Seal};
use crate::mobile::{self, Ui};
use crate::ops::ConflictAction;
use crate::size_map;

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
    fn progress(&mut self, path: &str, done: u64, total: u64, remaining: &str) {
        self.call("progress", "(Ljava/lang/String;Ljava/lang/String;JJ)I", &[path, remaining], &[done as i64, total as i64]);
    }

    fn low_space(&mut self, needed: u64, available: u64) -> bool {
        self.call("lowSpace", "(JJ)I", &[], &[needed as i64, available as i64]) == Some(1)
    }

    fn conflict(&mut self, source: &str, target: &str) -> ConflictAction {
        match self.call("conflict", "(Ljava/lang/String;Ljava/lang/String;)I", &[source, target], &[]) {
            Some(0) => ConflictAction::Skip,
            Some(1) => ConflictAction::Overwrite,
            Some(2) => ConflictAction::SkipAll,
            Some(3) => ConflictAction::OverwriteAll,
            Some(5) => ConflictAction::KeepBoth,
            Some(6) => ConflictAction::KeepBothAll,
            _ => ConflictAction::Abort,
        }
    }
}

/// The classes of Kotlin that the core calls on its own.
struct Java {
    vm: JavaVM,
    net: GlobalRef,
    token_key: GlobalRef,
    prompts: GlobalRef,
}

impl From<jni::errors::Error> for drive::Error {
    fn from(error: jni::errors::Error) -> drive::Error {
        drive::Error::Other(error.to_string())
    }
}

/// Runs `body` in a frame that frees its objects; a Java exception becomes an error with its text.
fn call_java<R>(vm: &JavaVM, body: impl FnOnce(&mut JNIEnv) -> drive::Result<R>) -> drive::Result<R> {
    let mut env = vm.attach_current_thread()?;
    let result = env.with_local_frame(32, body);
    if !env.exception_check()? {
        return result;
    }
    let exception = env.exception_occurred()?;
    env.exception_clear()?;
    let message = env.with_local_frame(8, |env| -> jni::errors::Result<String> {
        let text = JString::from(env.call_method(&exception, "toString", "()Ljava/lang/String;", &[])?.l()?);
        let message = JString::from(env.call_method(&exception, "getMessage", "()Ljava/lang/String;", &[])?.l()?);
        string(env, if message.is_null() { &text } else { &message })
    });
    env.delete_local_ref(exception)?;
    Err(drive::Error::Other(message?))
}

impl Http for Java {
    fn send(
        &self,
        request: &Request,
        output: Option<&Path>,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(u64),
    ) -> drive::Result<Response> {
        if cancel.load(Ordering::Relaxed) {
            return Err(drive::Error::Cancelled);
        }
        let result = call_java(&self.vm, |env| {
            let headers = env.new_object_array(2 * request.headers.len() as i32, "java/lang/String", JObject::null())?;
            let texts = request.headers.iter().flat_map(|(name, value)| [*name, value.as_str()]);
            for (index, text) in texts.enumerate() {
                let text = env.new_string(text)?;
                env.set_object_array_element(&headers, index as i32, &text)?;
                env.delete_local_ref(text)?;
            }
            let body = match request.body {
                Some(body) => env.byte_array_from_slice(body)?.into(),
                None => JObject::null(),
            };
            let (method, url) = (JObject::from(env.new_string(request.method)?), JObject::from(env.new_string(&request.url)?));
            // Only what belongs to the job is interrupted together with it.
            let of_job = std::ptr::eq(cancel, &CANCEL);
            let exchange = env
                .call_static_method(
                    &self.net,
                    "open",
                    "(Ljava/lang/String;Ljava/lang/String;[Ljava/lang/String;[BZ)Lcz/k4/salamander/Net$Exchange;",
                    &[(&method).into(), (&url).into(), (&headers).into(), (&body).into(), of_job.into()],
                )?
                .l()?;
            let received = receive(env, &exchange, output, cancel, progress);
            // The exception that ended the exchange has to wait until it is closed.
            let pending = if env.exception_check()? { Some(env.exception_occurred()?) } else { None };
            env.exception_clear()?;
            env.call_method(&exchange, "close", "()V", &[])?;
            if let Some(exception) = pending {
                env.throw(exception)?;
            }
            received
        });
        // An interrupted exchange ends with some error of its own.
        if result.is_err() && cancel.load(Ordering::Relaxed) {
            return Err(drive::Error::Cancelled);
        }
        result
    }
}

fn receive(
    env: &mut JNIEnv,
    exchange: &JObject,
    output: Option<&Path>,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> drive::Result<Response> {
    let mut response = Response { status: env.call_method(exchange, "getStatus", "()I", &[])?.i()? as u16, ..Response::default() };
    for header in Header::ALL {
        let name = JObject::from(env.new_string(header.name())?);
        let value = env.call_method(exchange, "header", "(Ljava/lang/String;)Ljava/lang/String;", &[(&name).into()])?.l()?;
        if !value.is_null() {
            response.headers[header as usize] = Some(string(env, &JString::from(value))?);
        }
    }
    let written = |error: std::io::Error| drive::Error::Other(format!("soubor nelze zapsat: {error}"));
    let mut file = match output {
        Some(output) if response.is_success() => {
            Some(fs::OpenOptions::new().write(true).create_new(true).open(output).map_err(written)?)
        }
        _ => None,
    };
    let array: JByteArray = env.new_byte_array(1 << 16)?;
    let mut buffer = vec![0i8; 1 << 16];
    let mut done = 0;
    loop {
        let length = env.call_method(exchange, "read", "([B)I", &[(&array).into()])?.i()?;
        // An interrupted exchange may look like a finished one.
        if cancel.load(Ordering::Relaxed) {
            return Err(drive::Error::Cancelled);
        }
        let Ok(length) = usize::try_from(length) else { return Ok(response) };
        env.get_byte_array_region(&array, 0, &mut buffer[..length])?;
        let data = buffer[..length].iter().map(|byte| *byte as u8);
        match &mut file {
            Some(file) => {
                file.write_all(&data.collect::<Vec<u8>>()).map_err(written)?;
                done += length as u64;
                progress(done);
            }
            None => response.body.extend(data),
        }
    }
}

impl Java {
    fn crypt(&self, method: &str, data: &[u8]) -> Result<Vec<u8>, String> {
        let result = call_java(&self.vm, |env| {
            let data = JObject::from(env.byte_array_from_slice(data)?);
            let result = env.call_static_method(&self.token_key, method, "([B)[B", &[(&data).into()])?.l()?;
            Ok(env.convert_byte_array(JByteArray::from(result))?)
        });
        result.map_err(|error| format!("Klíč v telefonu nejde použít: {error}"))
    }
}

impl Prompts for Java {
    fn ask(&self, server: &str, question: &Question) -> Option<Answer> {
        let flag = |value: bool| if value { "1" } else { "" }.to_owned();
        // The kind, its text, another one, whether it is asked again, and the initial choice.
        let fields = match question {
            Question::HostKey { algorithm, fingerprint } => ["key".to_owned(), fingerprint.clone(), algorithm.clone(), flag(false), flag(false)],
            Question::Password { again, save } => ["password".to_owned(), String::new(), String::new(), flag(*again), flag(*save)],
            Question::Passphrase { file, again } => ["passphrase".to_owned(), file.clone(), String::new(), flag(*again), flag(false)],
            Question::Challenge { text, echo } => ["challenge".to_owned(), text.clone(), String::new(), flag(false), flag(*echo)],
        };
        let answer = call_java(&self.vm, |env| {
            let array = env.new_object_array(fields.len() as i32, "java/lang/String", JObject::null())?;
            for (index, field) in fields.iter().enumerate() {
                let field = env.new_string(field)?;
                env.set_object_array_element(&array, index as i32, &field)?;
            }
            let server = JObject::from(env.new_string(server)?);
            let signature = "(Ljava/lang/String;[Ljava/lang/String;)[Ljava/lang/String;";
            let answer = env.call_static_method(&self.prompts, "ask", signature, &[(&server).into(), (&array).into()])?.l()?;
            if answer.is_null() {
                return Ok(None);
            }
            let answer = JObjectArray::from(answer);
            let mut field = |index| -> drive::Result<String> {
                let text = JString::from(env.get_object_array_element(&answer, index)?);
                Ok(string(env, &text)?)
            };
            Ok(Some(Answer { text: field(0)?, save: field(1)? == "1" }))
        });
        answer.ok().flatten()
    }
}

struct TokenKey(Arc<Java>);

impl Seal for TokenKey {
    fn seal(&self, plain: &[u8]) -> Result<Vec<u8>, String> {
        self.0.crypt("seal", plain)
    }

    fn open(&self, sealed: &[u8]) -> Result<Vec<u8>, String> {
        self.0.crypt("open", sealed)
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

fn strings(env: &mut JNIEnv, array: &JObjectArray) -> jni::errors::Result<Vec<String>> {
    let mut strings = Vec::new();
    for index in 0..env.get_array_length(array)? {
        let item = JString::from(env.get_object_array_element(array, index)?);
        strings.push(string(env, &item)?);
        env.delete_local_ref(item)?;
    }
    Ok(strings)
}

fn paths(env: &mut JNIEnv, array: &JObjectArray) -> jni::errors::Result<Vec<PathBuf>> {
    Ok(strings(env, array)?.into_iter().map(PathBuf::from).collect())
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_init<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    temp: JString<'l>,
    accounts: JString<'l>,
) -> jstring {
    respond(env, |env| {
        std::env::set_var("TMPDIR", string(env, &temp)?);
        // Makes libarchive treat names as UTF-8; the initial "C" locale is plain ASCII.
        unsafe { libc::setlocale(libc::LC_CTYPE, b"C.UTF-8\0".as_ptr() as *const c_char) };
        crate::archive::cleanup_temp();
        if drive::global().is_err() {
            let mut class = |name: &str| {
                let class = env.find_class(name)?;
                env.new_global_ref(class)
            };
            let (net, token_key) = (class("cz/k4/salamander/Net")?, class("cz/k4/salamander/TokenKey")?);
            let prompts = class("cz/k4/salamander/Prompts")?;
            let java = Arc::new(Java { vm: env.get_java_vm()?, net, token_key, prompts });
            let accounts = PathBuf::from(string(env, &accounts)?);
            crate::remote::log::set_path(accounts.with_file_name("remote.log"));
            let seal = Arc::new(TokenKey(java.clone()));
            drive::set_global(Drives::load(accounts, java.clone(), seal, Endpoints::default(), java));
        }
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
extern "system" fn Java_cz_k4_salamander_Core_cancelJob<'l>(_: JNIEnv<'l>, _: JClass<'l>) {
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

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_version<'l>(env: JNIEnv<'l>, _: JClass<'l>, path: JString<'l>) -> jstring {
    respond(env, |env| Ok(mobile::version(Path::new(&string(env, &path)?))))
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_view<'l>(env: JNIEnv<'l>, _: JClass<'l>, path: JString<'l>, form: JString<'l>, end: jboolean) -> jstring {
    respond(env, |env| Ok(mobile::view(Path::new(&string(env, &path)?), &string(env, &form)?, end != 0)))
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_openText<'l>(env: JNIEnv<'l>, _: JClass<'l>, path: JString<'l>) -> jstring {
    respond(env, |env| Ok(mobile::open_text(Path::new(&string(env, &path)?))))
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_saveText<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    path: JString<'l>,
    text: JString<'l>,
    format: JString<'l>,
    expected: JString<'l>,
) -> jstring {
    respond(env, |env| {
        let (path, text) = (string(env, &path)?, string(env, &text)?);
        Ok(mobile::save_text(Path::new(&path), &text, &string(env, &format)?, &string(env, &expected)?))
    })
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_matching<'l>(env: JNIEnv<'l>, _: JClass<'l>, mask: JString<'l>, names: JObjectArray<'l>) -> jstring {
    respond(env, |env| Ok(mobile::matching(&string(env, &mask)?, &strings(env, &names)?)))
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_compare<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    left: JObjectArray<'l>,
    right: JObjectArray<'l>,
) -> jstring {
    respond(env, |env| Ok(mobile::compare(&strings(env, &left)?, &strings(env, &right)?)))
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_stat<'l>(env: JNIEnv<'l>, _: JClass<'l>, path: JString<'l>) -> jstring {
    respond(env, |env| Ok(mobile::stat(Path::new(&string(env, &path)?))))
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_cloudAccounts<'l>(env: JNIEnv<'l>, _: JClass<'l>) -> jstring {
    respond(env, |_| Ok(mobile::cloud_accounts()))
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_startSignIn<'l>(env: JNIEnv<'l>, _: JClass<'l>, kind: JString<'l>, name: JString<'l>) -> jstring {
    respond(env, |env| Ok(mobile::start_sign_in(&string(env, &kind)?, &string(env, &name)?)))
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_finishSignIn<'l>(env: JNIEnv<'l>, _: JClass<'l>) -> jstring {
    respond(env, |_| {
        CANCEL.store(false, Ordering::Relaxed);
        Ok(mobile::change_account("finish", &[], &CANCEL))
    })
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_changeAccount<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    job: JString<'l>,
    arguments: JObjectArray<'l>,
) -> jstring {
    respond(env, |env| {
        let job = string(env, &job)?;
        Ok(mobile::change_account(&job, &strings(env, &arguments)?, &AtomicBool::new(false)))
    })
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_servers<'l>(env: JNIEnv<'l>, _: JClass<'l>) -> jstring {
    respond(env, |_| Ok(mobile::servers()))
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_changeServer<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    job: JString<'l>,
    arguments: JObjectArray<'l>,
) -> jstring {
    respond(env, |env| {
        let job = string(env, &job)?;
        Ok(mobile::change_server(&job, &strings(env, &arguments)?))
    })
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_enterServer<'l>(env: JNIEnv<'l>, _: JClass<'l>, id: JString<'l>) -> jstring {
    respond(env, |env| Ok(mobile::enter_server(&string(env, &id)?)))
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_openMap<'l>(env: JNIEnv<'l>, _: JClass<'l>, id: JString<'l>) -> jstring {
    respond(env, |env| {
        size_map::open(&string(env, &id)?);
        Ok(String::new())
    })
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_scanMap<'l>(env: JNIEnv<'l>, _: JClass<'l>, id: JString<'l>, path: JString<'l>) -> jstring {
    respond(env, |env| {
        size_map::scan(&string(env, &id)?, Path::new(&string(env, &path)?));
        Ok(String::new())
    })
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_closeMap<'l>(env: JNIEnv<'l>, _: JClass<'l>, id: JString<'l>) -> jstring {
    respond(env, |env| {
        size_map::close(&string(env, &id)?);
        Ok(String::new())
    })
}

#[no_mangle]
extern "system" fn Java_cz_k4_salamander_Core_layoutMap<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    id: JString<'l>,
    shown: JString<'l>,
    width: jfloat,
    height: jfloat,
    line: jfloat,
    unit: jfloat,
) -> jstring {
    respond(env, |env| {
        let (id, shown) = (string(env, &id)?, string(env, &shown)?);
        Ok(size_map::layout(&id, Path::new(&shown), width, height, line, unit))
    })
}
