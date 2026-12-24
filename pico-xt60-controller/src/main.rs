#![no_std]
#![no_main]

//! Minimal RP2040 XT60 charger gate controller.
//!
//! - `GP20`: input with internal pull-up (active-LOW TX/charge enable signal from `pico-interface`).
//! - `GP1`: push-pull output, strictly tracking `GP1 = !GP20` (default `LOW` on power-up / disconnect).
//! - `GP25`: onboard green LED mirroring `GP1`.

use embassy_executor::Spawner;
use embassy_rp::gpio::{Input, Level, Output, Pull};
use {defmt_rtt as _, panic_probe as _};

#[embassy_executor::main]
async fn main(_spawner: Spawner) {
    let p = embassy_rp::init(Default::default());

    let mut input = Input::new(p.PIN_20, Pull::Up);
    let mut out = Output::new(p.PIN_1, Level::Low);
    let mut led = Output::new(p.PIN_25, Level::Low);

    loop {
        if input.is_low() {
            out.set_high();
            led.set_high();
            input.wait_for_high().await;
        } else {
            out.set_low();
            led.set_low();
            input.wait_for_low().await;
        }
    }
}
