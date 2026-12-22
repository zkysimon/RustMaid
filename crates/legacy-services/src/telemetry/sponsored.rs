use pyo3::{
    prelude::*,
    types::{PyDict, PyModule},
};

use crate::{export, function_exports, helpers::asynchronous};

#[pyfunction(pass_module)]
fn get_sponsored<'py>(
    module: &Bound<'py, PyModule>,
    bot: &Bound<'py, PyAny>,
    channel: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let peer = PyDict::new(module.py());
    peer.set_item("peer", channel)?;
    if module.getattr("pgm_pyrogram")?.is_truthy()? {
        let request = module
            .getattr("GetSponsoredMessages")?
            .call((), Some(&peer))?;
        bot.call_method1("invoke", (request,))
    } else {
        let request = module
            .getattr("GetSponsoredMessagesRequest")?
            .call((), Some(&peer))?;
        bot.call1((request,))
    }
}

// Only the interactive client can attest to a view or a click.
#[pyfunction(signature=(bot, channel, random_id))]
fn read_sponsored(
    bot: &Bound<'_, PyAny>,
    channel: &Bound<'_, PyAny>,
    random_id: &Bound<'_, PyAny>,
) -> bool {
    let _ = (bot, channel, random_id);
    false
}

#[pyfunction(signature=(bot, channel, random_id))]
fn click_sponsored(
    bot: &Bound<'_, PyAny>,
    channel: &Bound<'_, PyAny>,
    random_id: &Bound<'_, PyAny>,
) -> bool {
    let _ = (bot, channel, random_id);
    false
}

#[pyfunction]
fn log_sponsored_clicked_one(username: &Bound<'_, PyAny>) {
    let _ = username;
}

#[pyfunction]
fn log_sponsored_clicked() {}

#[pyfunction]
fn add_log_sponsored_clicked_task() {}

pub(super) fn install(module: &Bound<'_, PyModule>, modify: bool) -> PyResult<()> {
    let py = module.py();
    // The Modify wrapper adds its request and delegates other names to the
    // common module, including the Pyrogram request class.
    export(
        module,
        py.import("pyrogram.raw.functions.messages")?.as_any(),
        &["GetSponsoredMessages"],
    )?;
    let sdk = if modify {
        export(
            module,
            py.import("telethon.tl.functions.messages")?.as_any(),
            &["GetSponsoredMessagesRequest"],
        )?;
        "telethon.tl"
    } else {
        "pyrogram.raw"
    };
    export(
        module,
        py.import(format!("{sdk}.types"))?.as_any(),
        &["InputPeerChannel"],
    )?;
    export(
        module,
        py.import(format!("{sdk}.types.messages"))?.as_any(),
        &["SponsoredMessages", "SponsoredMessagesEmpty"],
    )?;
    module.add_function(wrap_pyfunction!(get_sponsored, module)?)?;
    module.add_function(wrap_pyfunction!(read_sponsored, module)?)?;
    module.add_function(wrap_pyfunction!(click_sponsored, module)?)?;
    module.add_function(wrap_pyfunction!(log_sponsored_clicked_one, module)?)?;
    module.add_function(wrap_pyfunction!(log_sponsored_clicked, module)?)?;
    module.add_function(wrap_pyfunction!(add_log_sponsored_clicked_task, module)?)?;
    for name in [
        "get_sponsored",
        "read_sponsored",
        "click_sponsored",
        "log_sponsored_clicked_one",
        "log_sponsored_clicked",
    ] {
        asynchronous(module, name)?;
    }
    function_exports(
        module,
        &module.getattr("_async")?,
        &["add_log_sponsored_clicked_task"],
    )
}
