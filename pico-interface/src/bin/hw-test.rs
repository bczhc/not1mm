#![no_std]
#![no_main]

//! Standalone hardware bring-up test firmware for `pico-interface`.
//!
//! Immediately on power-up (no USB required):
//! - `GP14` (active-LOW PWM LED with afterglow): ON 0.3 s -> OFF 1.0 s, repeat.
//! - `GP4` (output + internal pull-up, active-LOW TX/charger): ON (LOW) 0.3 s -> OFF (HIGH) 1.0 s, repeat.
//! - `GP25` (onboard green LED): mirrors the 0.3 s ON / 1.0 s OFF cycle.

use core::sync::atomic::{AtomicBool, Ordering};

use defmt::unwrap;
use embassy_executor::Spawner;
use embassy_rp::gpio::{Flex, Level, Output, Pull};
use embassy_rp::peripherals::{PIN_14, PWM_SLICE7};
use embassy_rp::pwm::{Config as PwmConfig, Pwm, SetDutyCycle};
use embassy_rp::Peri;
use embassy_time::{Duration, Ticker, Timer};
use {defmt_rtt as _, panic_probe as _};

const PWM_TOP: u16 = 4095;
const LED_ATTACK_STEP: u16 = 6554;
const LED_DECAY_NUM: u32 = 982;
const LED_DECAY_DEN: u32 = 1000;

static LED_TARGET: AtomicBool = AtomicBool::new(false);

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let p = embassy_rp::init(Default::default());

    spawner.spawn(unwrap!(led_pwm_task(p.PWM_SLICE7, p.PIN_14)));

    let mut onboard_led = Output::new(p.PIN_25, Level::Low);

    let mut charger = Flex::new(p.PIN_4);
    charger.set_pull(Pull::Up);
    charger.set_high();
    charger.set_as_output();

    loop {
        // ON for 0.3 s: LED lit (GP14 -> LOW PWM), charger active (GP4 = LOW)
        LED_TARGET.store(true, Ordering::Relaxed);
        charger.set_low();
        onboard_led.set_high();
        Timer::after(Duration::from_millis(300)).await;

        // OFF for 1.0 s: LED afterglows back to HIGH (GP14 = HIGH), charger off (GP4 = HIGH)
        LED_TARGET.store(false, Ordering::Relaxed);
        charger.set_high();
        onboard_led.set_low();
        Timer::after(Duration::from_millis(1000)).await;
    }
}

#[embassy_executor::task]
async fn led_pwm_task(slice: Peri<'static, PWM_SLICE7>, pin: Peri<'static, PIN_14>) {
    let mut cfg = PwmConfig::default();
    cfg.top = PWM_TOP;
    cfg.invert_a = true;
    cfg.compare_a = 0;

    let mut pwm = Pwm::new_output_a(slice, pin, cfg);
    let mut ticker = Ticker::every(Duration::from_millis(1));
    let mut env: u16 = 0;
    let mut last_duty: u16 = 0;

    loop {
        ticker.next().await;

        if LED_TARGET.load(Ordering::Relaxed) {
            env = env.saturating_add(LED_ATTACK_STEP);
        } else if env > 0 {
            let next = ((env as u32) * LED_DECAY_NUM) / LED_DECAY_DEN;
            env = if next < 16 { 0 } else { next as u16 };
        }

        let duty = (((env as u32) * (env as u32)) >> 20) as u16;
        if duty != last_duty {
            let _ = pwm.set_duty_cycle(duty);
            last_duty = duty;
        }
    }
}
