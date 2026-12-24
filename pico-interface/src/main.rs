#![no_std]
#![no_main]

use core::sync::atomic::{AtomicBool, Ordering};

use defmt::unwrap;
use embassy_executor::Spawner;
use embassy_futures::join::join3;
use embassy_futures::yield_now;
use embassy_rp::bind_interrupts;
use embassy_rp::gpio::{Flex, Input, Level, Output, Pull};
use embassy_rp::peripherals::{PIN_14, PIN_4, PWM_SLICE7, USB};
use embassy_rp::pwm::{Config as PwmConfig, Pwm, SetDutyCycle};
use embassy_rp::usb::{Driver, InterruptHandler};
use embassy_rp::Peri;
use embassy_sync::blocking_mutex::raw::ThreadModeRawMutex;
use embassy_sync::channel::Channel as SyncChannel;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Ticker};
use embassy_usb::class::cdc_acm::{CdcAcmClass, State};
use embassy_usb::driver::EndpointError;
use embassy_usb::{Builder, Config};
use {defmt_rtt as _, panic_probe as _};

bind_interrupts!(struct Irqs {
    USBCTRL_IRQ => InterruptHandler<USB>;
});

// ── Single-byte USB CDC protocol (see PROTOCOL.md) ────────────────────────────

// Upstream: Pico -> PC (raw paddle edges)
const CODE_DIT_ON: u8 = 0x01;
const CODE_DIT_OFF: u8 = 0x02;
const CODE_DAH_ON: u8 = 0x03;
const CODE_DAH_OFF: u8 = 0x04;

// Downstream: PC -> Pico (hardware outputs)
const CMD_LED_OFF: u8 = 0x10;
const CMD_LED_ON: u8 = 0x11;
const CMD_CHARGER_OFF: u8 = 0x20;
const CMD_CHARGER_ON: u8 = 0x21;

const MAX_PACKET_SIZE: usize = 64;

/// 12-bit PWM top (`125 MHz / 4096 ≈ 30.5 kHz`, silent and flicker-free).
const PWM_TOP: u16 = 4095;

/// Envelope step per 1 ms tick while LED target is ON (~10 ms fast attack to full).
const LED_ATTACK_STEP: u16 = 6554;
/// Exponential afterglow decay per 1 ms tick (`0.982^55 ≈ 0.37`, ~180 ms smooth fade).
const LED_DECAY_NUM: u32 = 982;
const LED_DECAY_DEN: u32 = 1000;

static TX_QUEUE: SyncChannel<ThreadModeRawMutex, u8, 64> = SyncChannel::new();
static LED_TARGET: AtomicBool = AtomicBool::new(false);
static CHARGER_SIGNAL: Signal<ThreadModeRawMutex, bool> = Signal::new();

struct PaddleChannel<'d> {
    pin: Input<'d>,
    last_pressed: bool,
    code_on: u8,
    code_off: u8,
}

impl<'d> PaddleChannel<'d> {
    #[inline(always)]
    fn new(pin: Input<'d>, code_on: u8, code_off: u8) -> Self {
        let last_pressed = pin.is_low();
        Self {
            pin,
            last_pressed,
            code_on,
            code_off,
        }
    }
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let p = embassy_rp::init(Default::default());

    let driver = Driver::new(p.USB, Irqs);
    spawner.spawn(unwrap!(usb_serial_task(driver)));
    spawner.spawn(unwrap!(led_pwm_task(p.PWM_SLICE7, p.PIN_14)));
    spawner.spawn(unwrap!(charger_task(p.PIN_4)));

    let mut onboard_led = Output::new(p.PIN_25, Level::Low);
    let mut last_onboard_on = false;

    let mut channels = [
        PaddleChannel::new(Input::new(p.PIN_2, Pull::Up), CODE_DIT_ON, CODE_DIT_OFF),
        PaddleChannel::new(Input::new(p.PIN_3, Pull::Up), CODE_DAH_ON, CODE_DAH_OFF),
    ];

    loop {
        let mut paddle_active = false;
        for ch in &mut channels {
            let pressed = ch.pin.is_low();
            if pressed != ch.last_pressed {
                let code = if pressed { ch.code_on } else { ch.code_off };
                let _ = TX_QUEUE.try_send(code);
                ch.last_pressed = pressed;
            }
            if pressed {
                paddle_active = true;
            }
        }

        if paddle_active != last_onboard_on {
            onboard_led.set_level(paddle_active.into());
            last_onboard_on = paddle_active;
        }

        yield_now().await;
    }
}

/// Drive the external CW signal LED on `GP14` (`PWM_SLICE7` Ch A, active-LOW) with fast attack
/// and smooth gamma-corrected exponential afterglow.
///
/// Polarity: `GP14 = LOW` when lit, `GP14 = HIGH` when off / idle (`invert_a = true`, `compare_a = 0`).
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

        // Gamma ≈ 2.0 curve: `(env^2) >> 20` maps `0..=65535` cleanly onto `0..=4095`.
        // With `invert_a = true`, `duty = 0` keeps GP14 strictly HIGH (idle/off).
        let duty = (((env as u32) * (env as u32)) >> 20) as u16;
        if duty != last_duty {
            let _ = pwm.set_duty_cycle(duty);
            last_duty = duty;
        }
    }
}

/// Drive the external TX / charger control pin on `GP4` (output with internal pull-up):
/// active-LOW on TX (`LOW` during TX, `HIGH` on RX / idle / USB disconnect).
#[embassy_executor::task]
async fn charger_task(pin: Peri<'static, PIN_4>) {
    let mut out = Flex::new(pin);
    out.set_pull(Pull::Up);
    out.set_high();
    out.set_as_output();
    loop {
        let tx_on = CHARGER_SIGNAL.wait().await;
        if tx_on {
            out.set_low();
        } else {
            out.set_high();
        }
    }
}

#[inline]
fn fail_safe_outputs_off() {
    LED_TARGET.store(false, Ordering::Relaxed);
    CHARGER_SIGNAL.signal(false);
}

#[embassy_executor::task]
async fn usb_serial_task(driver: Driver<'static, USB>) {
    let mut config = Config::new(0xc0de, 0xcafe);
    config.manufacturer = Some("CW Keyer");
    config.product = Some("Pico Keyer Interface");
    config.max_power = 100;
    config.max_packet_size_0 = MAX_PACKET_SIZE as u8;

    let mut config_desc = [0u8; 256];
    let mut bos_desc = [0u8; 256];
    let mut msos_desc = [0u8; 256];
    let mut control_buf = [0u8; 64];
    let mut cdc_state = State::new();

    let mut builder = Builder::new(
        driver,
        config,
        &mut config_desc,
        &mut bos_desc,
        &mut msos_desc,
        &mut control_buf,
    );

    let class = CdcAcmClass::new(&mut builder, &mut cdc_state, MAX_PACKET_SIZE as u16);
    let (mut sender, mut receiver) = class.split();

    let mut usb = builder.build();

    let usb_fut = usb.run();

    let tx_fut = async {
        // Keep packets strictly shorter than MAX_PACKET_SIZE so every USB bulk
        // transfer is a short packet and flushed immediately without a ZLP.
        let mut buf = [0u8; MAX_PACKET_SIZE - 1];
        loop {
            sender.wait_connection().await;
            TX_QUEUE.clear();

            loop {
                buf[0] = TX_QUEUE.receive().await;
                let mut len = 1;
                while len < buf.len() {
                    match TX_QUEUE.try_receive() {
                        Ok(b) => {
                            buf[len] = b;
                            len += 1;
                        }
                        Err(_) => break,
                    }
                }

                if sender.write_packet(&buf[..len]).await.is_err() {
                    break;
                }
            }
        }
    };

    let rx_fut = async {
        let mut buf = [0u8; MAX_PACKET_SIZE];
        loop {
            fail_safe_outputs_off();
            receiver.wait_connection().await;
            loop {
                match receiver.read_packet(&mut buf).await {
                    Ok(n) => {
                        for &cmd in &buf[..n] {
                            match cmd {
                                CMD_LED_OFF => LED_TARGET.store(false, Ordering::Relaxed),
                                CMD_LED_ON => LED_TARGET.store(true, Ordering::Relaxed),
                                CMD_CHARGER_OFF => CHARGER_SIGNAL.signal(false),
                                CMD_CHARGER_ON => CHARGER_SIGNAL.signal(true),
                                _ => {}
                            }
                        }
                    }
                    Err(EndpointError::Disabled) => {
                        fail_safe_outputs_off();
                        break;
                    }
                    Err(_) => {}
                }
            }
        }
    };

    join3(usb_fut, tx_fut, rx_fut).await;
}
