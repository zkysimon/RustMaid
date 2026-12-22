use crate::helpers::asynchronous;
use pyo3::{
    exceptions::{PyModuleNotFoundError, PyOSError, PyValueError},
    prelude::*,
    types::{PyBytes, PyDict, PyModule},
};

fn translated(lang: &Bound<'_, PyAny>, key: &str) -> PyResult<String> {
    lang.call1((key,))?.str()?.extract()
}

fn text_or(lang: &Bound<'_, PyAny>, value: &Bound<'_, PyAny>, fallback: &str) -> PyResult<String> {
    if value.is_truthy()? {
        value.str()?.extract()
    } else {
        translated(lang, fallback)
    }
}

fn yes_no(lang: &Bound<'_, PyAny>, value: &Bound<'_, PyAny>) -> PyResult<String> {
    translated(
        lang,
        if value.is_truthy()? {
            "profile_yes"
        } else {
            "profile_no"
        },
    )
}

fn caption(
    lang: &Bound<'_, PyAny>,
    icon: &str,
    title: &str,
    entity: &Bound<'_, PyAny>,
    fields: &[(&str, String)],
) -> PyResult<String> {
    let username = entity.getattr("username")?;
    let handle = if username.is_truthy()? {
        format!("@{}", username.str()?)
    } else {
        translated(lang, "profile_noset")?
    };
    let mut lines = vec![
        format!("**{icon} {}:**", translated(lang, title)?),
        format!("**{}:** {handle}", translated(lang, "profile_username")?),
        format!("**ID:** `{}`", entity.getattr("id")?.str()?),
    ];
    for (key, value) in fields {
        lines.push(format!("**{}:** {value}", translated(lang, key)?));
    }
    Ok(lines.join("\n"))
}

#[pyfunction(pass_module)]
fn user_caption(module: &Bound<'_, PyModule>, info: &Bound<'_, PyAny>) -> PyResult<String> {
    let user = info.getattr("users")?.get_item(0)?;
    let full = info.getattr("full_user")?;
    let lang = module.getattr("lang")?;
    let kind = if user.getattr("bot")?.is_truthy()? {
        "Bot".to_owned()
    } else {
        translated(&lang, "profile_user")?
    };
    let first = user.getattr("first_name")?;
    let first = if first.is_truthy()? {
        first.extract::<String>()?.replace('\u{2060}', "")
    } else {
        String::new()
    };
    let last = user.getattr("last_name")?;
    let last = if last.is_truthy()? {
        last.extract::<String>()?.replace('\u{2060}', "")
    } else {
        translated(&lang, "profile_noset")?
    };
    let mut text = caption(
        &lang,
        "👤",
        "profile_name",
        &user,
        &[
            (
                "profile_fname",
                format!("[{first}](tg://user?id={})", user.getattr("id")?.str()?),
            ),
            ("profile_lname", last),
            (
                "profile_bio",
                text_or(&lang, &full.getattr("about")?, "profile_nobio")?,
            ),
            (
                "profile_gic",
                full.getattr("common_chats_count")?.str()?.extract()?,
            ),
            (
                "profile_verified",
                yes_no(&lang, &user.getattr("verified")?)?,
            ),
            (
                "profile_restricted",
                yes_no(&lang, &user.getattr("restricted")?)?,
            ),
            ("profile_type", kind),
        ],
    )?;
    text.push('\n');
    Ok(text)
}

#[pyfunction(pass_module)]
fn channel_caption(module: &Bound<'_, PyModule>, info: &Bound<'_, PyAny>) -> PyResult<String> {
    let channel = info.getattr("chats")?.get_item(0)?;
    let full = info.getattr("full_chat")?;
    let lang = module.getattr("lang")?;
    let kind = if channel.getattr("megagroup")?.is_truthy()? {
        "profile_group"
    } else {
        "profile_channel"
    };
    caption(
        &lang,
        "🏢",
        "profile_entity_info",
        &channel,
        &[
            ("profile_title", channel.getattr("title")?.str()?.extract()?),
            ("profile_type", translated(&lang, kind)?),
            (
                "profile_bio",
                text_or(&lang, &full.getattr("about")?, "profile_noset")?,
            ),
            (
                "profile_members",
                full.getattr("participants_count")?.str()?.extract()?,
            ),
            (
                "profile_verified",
                yes_no(&lang, &channel.getattr("verified")?)?,
            ),
            (
                "profile_restricted",
                yes_no(&lang, &channel.getattr("restricted")?)?,
            ),
        ],
    )
}

#[pyfunction(pass_module)]
fn get_user_profile_caption<'py>(
    module: &Bound<'py, PyModule>,
    context: &Bound<'py, PyAny>,
    target_entity: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let request = module
        .py()
        .import("telethon.tl.functions.users")?
        .call_method1("GetFullUserRequest", (target_entity,))?;
    let response = context.getattr("client")?.call1((request,))?;
    module
        .getattr("_async")?
        .call_method1("then", (response, wrap_pyfunction!(user_caption, module)?))
}

#[pyfunction(pass_module)]
fn get_channel_profile_caption<'py>(
    module: &Bound<'py, PyModule>,
    context: &Bound<'py, PyAny>,
    target_entity: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let request = module
        .py()
        .import("telethon.tl.functions.channels")?
        .call_method1("GetFullChannelRequest", (target_entity,))?;
    let response = context.getattr("client")?.call1((request,))?;
    module.getattr("_async")?.call_method1(
        "then",
        (response, wrap_pyfunction!(channel_caption, module)?),
    )
}

fn resized<'py>(
    data: &Bound<'py, PyAny>,
    bytes_io: &Bound<'py, PyAny>,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    let py = data.py();
    // Pillow is optional in the pinned Telethon SDK. A worker without its
    // codec can still return the exact bytes supplied by the download.
    let pillow = match py.import("PIL.Image") {
        Ok(module) => module,
        Err(err)
            if err.is_instance_of::<PyModuleNotFoundError>(py)
                && matches!(
                    err.value(py)
                        .getattr("name")?
                        .extract::<Option<String>>()?
                        .as_deref(),
                    Some("PIL" | "PIL.Image")
                ) =>
        {
            return Ok(None)
        }
        Err(err) => return Err(err),
    };
    let image = pillow.call_method1("open", (bytes_io.call1((data,))?,))?;
    let width: u64 = image.getattr("width")?.extract()?;
    if width <= 300 {
        return Ok(None);
    }
    let height: u32 = image.getattr("height")?.extract()?;
    let size = (300, (u64::from(height) * 300 / width).max(1));
    let bicubic = pillow.getattr("Resampling")?.getattr("BICUBIC")?;
    let rgb = image
        .call_method1("resize", (size, bicubic))?
        .call_method1("convert", ("RGB",))?;
    let output = bytes_io.call0()?;
    let options = PyDict::new(py);
    options.set_item("quality", 85)?;
    rgb.call_method("save", (&output, "JPEG"), Some(&options))?;
    Ok(Some(output))
}

#[pyfunction]
fn photo_stream<'py>(data: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let py = data.py();
    if !data.is_truthy()? {
        return Ok(py.None().into_bound(py));
    }
    let bytes_io = py.import("io")?.getattr("BytesIO")?;
    let resized = match resized(data, &bytes_io) {
        Err(err)
            if err.is_instance_of::<PyOSError>(py) || err.is_instance_of::<PyValueError>(py) =>
        {
            None
        }
        result => result?,
    };
    let output = match resized {
        Some(output) => output,
        None => bytes_io.call1((data,))?,
    };
    output.setattr("name", "profile_photo.jpg")?;
    output.call_method1("seek", (0,))?;
    Ok(output)
}

#[pyfunction(pass_module)]
fn download_profile_photo<'py>(
    module: &Bound<'py, PyModule>,
    context: &Bound<'py, PyAny>,
    target_entity: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let options = PyDict::new(py);
    options.set_item("file", py.get_type::<PyBytes>())?;
    options.set_item("download_big", true)?;
    let download = context.getattr("client")?.call_method(
        "download_profile_photo",
        (target_entity,),
        Some(&options),
    )?;
    module
        .getattr("_async")?
        .call_method1("then", (download, wrap_pyfunction!(photo_stream, py)?))
}

pub(super) fn install(module: &Bound<'_, PyModule>, glue: &Bound<'_, PyAny>) -> PyResult<()> {
    module.setattr("_async", glue)?;
    module.add_function(wrap_pyfunction!(get_user_profile_caption, module)?)?;
    module.add_function(wrap_pyfunction!(get_channel_profile_caption, module)?)?;
    module.add_function(wrap_pyfunction!(download_profile_photo, module)?)?;
    let py = module.py();
    let message = "Message".into_pyobject(py)?.into_any();
    let text = py.get_type::<pyo3::types::PyString>().into_any();
    let typing = py.import("typing")?;
    let targets = typing.getattr("Union")?.get_item(("User", "Channel"))?;
    let stream = typing.getattr("Optional")?.get_item("BytesIO")?;
    for (name, entity, result) in [
        (
            "get_user_profile_caption",
            "User".into_pyobject(py)?.into_any(),
            text.clone(),
        ),
        (
            "get_channel_profile_caption",
            "Channel".into_pyobject(py)?.into_any(),
            text,
        ),
        ("download_profile_photo", targets, stream),
    ] {
        asynchronous(module, name)?;
        let function = module.getattr(name)?;
        crate::annotate(&function, Some(("context", &message)), None)?;
        crate::annotate(&function, Some(("target_entity", &entity)), Some(&result))?;
        function
            .getattr("__annotations__")?
            .set_item("context", &message)?;
    }
    Ok(())
}
