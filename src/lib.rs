#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

#[cfg(target_arch = "wasm32")]
mod edge;
#[cfg(any(test, target_arch = "wasm32"))]
mod room;
