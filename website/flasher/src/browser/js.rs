use js_sys::{Array, Function, Promise, Reflect};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::Window;

use crate::FlashResult;

pub(super) fn string_field(object: &JsValue, name: &str) -> FlashResult<String> {
    Reflect::get(object, &name.into())
        .map_err(js_message)?
        .as_string()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("The release manifest is missing {name}."))
}

pub(super) fn number_field(object: &JsValue, name: &str) -> FlashResult<f64> {
    Reflect::get(object, &name.into())
        .map_err(js_message)?
        .as_f64()
        .ok_or_else(|| format!("The selected USB device did not report {name}."))
}

pub(super) fn call(object: &JsValue, name: &str, arguments: &[JsValue]) -> FlashResult<JsValue> {
    let function = Reflect::get(object, &name.into())
        .map_err(js_message)?
        .dyn_into::<Function>()
        .map_err(|_| format!("The browser does not implement {name}()."))?;
    let args = Array::new();
    for argument in arguments {
        args.push(argument);
    }
    function.apply(object, &args).map_err(js_message)
}

pub(super) fn promise_call(
    object: &JsValue,
    name: &str,
    arguments: &[JsValue],
) -> FlashResult<Promise> {
    call(object, name, arguments)?
        .dyn_into::<Promise>()
        .map_err(|_| format!("The browser returned an invalid {name}() result."))
}

pub(super) async fn await_call(
    object: &JsValue,
    name: &str,
    arguments: &[JsValue],
) -> FlashResult<JsValue> {
    JsFuture::from(promise_call(object, name, arguments)?)
        .await
        .map_err(js_message)
}

pub(super) async fn with_timeout(
    promise: Promise,
    timeout_ms: u32,
) -> FlashResult<Option<JsValue>> {
    let timeout = Promise::new(&mut |resolve, _| {
        let _ = window()
            .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, timeout_ms as i32);
    });
    let choices = Array::new();
    choices.push(&promise);
    choices.push(&timeout);
    let value = JsFuture::from(Promise::race(&choices))
        .await
        .map_err(js_message)?;
    Ok((!value.is_undefined()).then_some(value))
}

/// Monotonic milliseconds for wall-clock waits. `performance.now()` does not
/// step with the system clock; `Date::now` is only the fallback for a window
/// that somehow exposes no timing origin.
pub(super) fn now_ms() -> f64 {
    window()
        .performance()
        .map_or_else(js_sys::Date::now, |performance| performance.now())
}

pub(super) async fn pause(milliseconds: i32) {
    let delay = Promise::new(&mut |resolve, _| {
        let _ =
            window().set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, milliseconds);
    });
    let _ = JsFuture::from(delay).await;
}

pub(super) fn window() -> Window {
    web_sys::window().expect("browser window must exist")
}

pub(super) fn js_message(value: JsValue) -> String {
    let name = Reflect::get(&value, &"name".into())
        .ok()
        .and_then(|value| value.as_string());
    let message = Reflect::get(&value, &"message".into())
        .ok()
        .and_then(|value| value.as_string())
        .or_else(|| value.as_string())
        .unwrap_or_else(|| "Unknown browser error".into());
    match name {
        Some(name) if !name.is_empty() => format!("{name}: {message}"),
        _ => message,
    }
}
