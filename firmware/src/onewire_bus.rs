//! 1-Wire on a GPIO, bit-banged (the ESP32-C3 has no 1-Wire hardware).
//! Standard-speed timings from Maxim application note 126. Each time slot runs
//! with interrupts off (≤ 70 µs) so radio interrupts can't stretch it.
//!
//! Wiring: probes' data line to GPIO10 with a 4.7 kΩ pull-up to 3V3; probes
//! powered from 3V3 (three-wire, not parasite power). Every node looks for
//! probes there; with nothing connected the search simply finds none.

use esp_hal::delay::Delay;
use esp_hal::gpio::{AnyPin, DriveMode, Flex, InputConfig, OutputConfig, Pull};
use homesh_common::onewire::Bus;

/// The probes' GPIO on every node.
pub const PIN: u8 = 10;

/// The bus is held low (short circuit, or a probe wired backwards).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shorted;

pub struct OneWire {
    pin: Flex<'static>,
    delay: Delay,
}

impl OneWire {
    /// Take GPIO10. Call once.
    pub fn take() -> Self {
        // SAFETY: GPIO10 is reserved for probes in both firmwares and taken
        // only here.
        let mut pin = Flex::new(unsafe { AnyPin::steal(PIN) });
        // Open drain: we only ever pull low; the resistor pulls high. The
        // internal pull-up helps a little if the external one is missing.
        pin.apply_output_config(&OutputConfig::default().with_drive_mode(DriveMode::OpenDrain).with_pull(Pull::Up));
        pin.apply_input_config(&InputConfig::default().with_pull(Pull::Up));
        pin.set_high();
        pin.set_input_enable(true);
        pin.set_output_enable(true);
        Self { pin, delay: Delay::new() }
    }
}

impl Bus for OneWire {
    type Error = Shorted;

    fn reset(&mut self) -> Result<bool, Shorted> {
        if self.pin.is_low() {
            // Give a slow line (long cable) a moment before calling it shorted.
            self.delay.delay_micros(500);
            if self.pin.is_low() {
                return Err(Shorted);
            }
        }
        // Longer than 480 µs low is harmless, so this part may be interrupted.
        self.pin.set_low();
        self.delay.delay_micros(480);
        let present = critical_section::with(|_| {
            self.pin.set_high();
            self.delay.delay_micros(70);
            self.pin.is_low()
        });
        self.delay.delay_micros(410);
        Ok(present)
    }

    fn write_bit(&mut self, bit: bool) -> Result<(), Shorted> {
        critical_section::with(|_| {
            self.pin.set_low();
            if bit {
                self.delay.delay_micros(6);
                self.pin.set_high();
                self.delay.delay_micros(64);
            } else {
                self.delay.delay_micros(60);
                self.pin.set_high();
                self.delay.delay_micros(10);
            }
        });
        Ok(())
    }

    fn read_bit(&mut self) -> Result<bool, Shorted> {
        let bit = critical_section::with(|_| {
            self.pin.set_low();
            self.delay.delay_micros(6);
            self.pin.set_high();
            self.delay.delay_micros(9);
            let bit = self.pin.is_high();
            self.delay.delay_micros(55);
            bit
        });
        Ok(bit)
    }
}
