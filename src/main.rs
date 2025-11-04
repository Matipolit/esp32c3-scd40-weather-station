use anyhow::{bail, Result};

use esp_idf_hal::delay::FreeRtos;
use esp_idf_hal::gpio::PinDriver;
use esp_idf_hal::i2c::{self, I2cDriver};
use esp_idf_hal::peripherals::Peripherals;
use esp_idf_hal::units::Hertz;
use esp_idf_svc::sys as esp_idf_sys;
use log::info;

use esp_idf_hal::delay::Ets;
use scd4x::Scd4x;

use esp32_nimble::{
    enums::{ConnMode, DiscMode},
    BLEAdvertisementData, BLEDevice,
};

const SCD40_I2C_ADDRESS: u8 = 0x62;

fn blink_led(
    led: &mut PinDriver<'_, esp_idf_hal::gpio::Gpio8, esp_idf_hal::gpio::Output>,
    times: u8,
) {
    for _ in 0..times {
        led.set_low().ok();
        FreeRtos::delay_ms(200);
        led.set_high().ok();
        FreeRtos::delay_ms(200);
    }
}

fn main() -> Result<()> {
    esp_idf_sys::link_patches();
    esp_idf_svc::log::EspLogger::initialize_default();

    info!("╔════════════════════════════════════════════════════╗");
    info!("║   SCD40 + ESP32-C3 SuperMini + Deep Sleep (ROBUST) ║");
    info!("║   Corrected timings for SCD40 stabilization        ║");
    info!("╚════════════════════════════════════════════════════╝");

    let peripherals = Peripherals::take().unwrap();

    // Setup LED on GPIO8 (ESP32-C3 SuperMini built-in LED)
    let led_pin = peripherals.pins.gpio8;
    let mut led = PinDriver::output(led_pin)?;
    led.set_high()?; // Turn off LED by default
    info!("LED initialized and turned off");

    let sda_pin = peripherals.pins.gpio5;
    let scl_pin = peripherals.pins.gpio6;

    let i2c_config = i2c::config::Config::new()
        .baudrate(Hertz(10_000))
        .sda_enable_pullup(false)
        .scl_enable_pullup(false);

    info!("Initializing I2C on GPIO5 (SDA) and GPIO6 (SCL)...");
    let i2c_driver = I2cDriver::new(peripherals.i2c0, sda_pin, scl_pin, &i2c_config)?;

    let delay = Ets;

    info!("Initializing SCD40 sensor driver...");
    let mut scd40 = Scd4x::new(i2c_driver, delay);

    // KROK 1: Dłuższy czas na inicjalizację po włączeniu zasilania (Power-On Delay)
    info!("Waiting 1.1 seconds for sensor to enter idle state...");
    FreeRtos::delay_ms(1100); // Dajemy 1100ms (> 1000ms wymagane przez datasheet)

    match scd40.automatic_self_calibration() {
        Ok(is_enabled) => info!("Status of automatic self-calibration: {}", is_enabled),
        Err(e) => info!("⚠ Error enabling automatic self-calibration: {:?}", e),
    }

    // Zatrzymanie pomiarów na wszelki wypadek
    match scd40.stop_periodic_measurement() {
        Ok(_) => info!("✓ Stop command sent successfully."),
        Err(e) => info!(
            "⚠ Error sending stop command (can be normal on first boot): {:?}",
            e
        ),
    }

    info!("Waiting 600ms for stop command to complete...");
    FreeRtos::delay_ms(600);

    match scd40.reinit() {
        Ok(_) => info!("✓ Sensor reinitialized successfully."),
        Err(e) => info!("⚠ Error reinitializing sensor: {:?}", e),
    }

    info!("Waiting 30ms for sensor to re-initialize...");
    FreeRtos::delay_ms(30);

    // KROK 2: Uruchomienie pomiarów
    info!("Starting periodic measurement...");
    match scd40.start_periodic_measurement() {
        Ok(_) => info!("✓ Measurement started."),
        Err(e) => bail!("✗ Failed to start measurement: {:?}", e),
    }

    // KROK 3: Czekanie na stabilizację i pierwszy pomiar
    //
    // wait in a loop until data is ready

    while !scd40.data_ready_status().unwrap_or(false) {
        FreeRtos::delay_ms(1000);
        info!("Waiting for data...")
    }

    // KROK 5: Odczyt danych
    info!("Reading measurement data...");
    let measurement_result = scd40.measurement();

    match measurement_result {
        Ok(data) => {
            // Blink LED once on success
            blink_led(&mut led, 1);

            info!("╔════════ Sensor Reading ════════╗");
            info!("║ CO2:         {} ppm      ", data.co2);
            info!("║ Temperature: {:.2} °C        ", data.temperature);
            info!("║ Humidity:    {:.2} %         ", data.humidity);
            info!("╚════════════════════════════════╝");

            // Setup BLE advertising
            let ble_device = BLEDevice::take();
            let ble_advertising = ble_device.get_advertising();

            // Prepare manufacturer data with ID prefix
            let mfg_id: u16 = 0x004C; // Apple ID (you can use any ID)
            let mut payload = [0u8; 6];

            // Prepend manufacturer ID (little-endian)
            payload[0] = (mfg_id & 0xFF) as u8;
            payload[1] = ((mfg_id >> 8) & 0xFF) as u8;

            // Then add sensor data
            payload[2] = (data.co2 >> 8) as u8;
            payload[3] = (data.co2 & 0xFF) as u8;
            payload[4] = data.temperature as u8;
            payload[5] = data.humidity as u8;

            info!(
                "Payload: {:02x} {:02x} {:02x} {:02x} {:02x} {:02x}",
                payload[0], payload[1], payload[2], payload[3], payload[4], payload[5]
            );
            // Create advertisement data for legacy advertising
            let mut ad_data = BLEAdvertisementData::new();
            ad_data.name("SCD40-BLE");
            ad_data.manufacturer_data(&payload);

            // Configure and start standard (legacy) advertising
            {
                ble_advertising.lock().set_data(&mut ad_data).unwrap();
                match ble_advertising.lock().start() {
                    Ok(_) => info!("✓ BLE Standard Advertisement started"),
                    Err(e) => bail!("✗ Failed to start BLE Standard Advertisement: {:?}", e),
                }
            }

            // Keep advertising for a bit
            FreeRtos::delay_ms(10000);
        }
        Err(e) => {
            // Blink LED twice on error
            blink_led(&mut led, 2);
            bail!("✗ FAILED TO READ MEASUREMENT: {:?}", e);
        }
    }

    // Zatrzymanie pomiaru przed uśpieniem
    info!("Stopping measurement to save power...");
    match scd40.stop_periodic_measurement() {
        Ok(_) => info!("✓ Measurement stopped successfully."),
        Err(e) => bail!("✗ Failed to stop measurement: {:?}", e),
    }
    FreeRtos::delay_ms(500);

    // Głębokie uśpienie
    let sleep_duration_us: u64 = 50 * 1000 * 1000;
    info!("Entering deep sleep for 50 seconds...\n");
    unsafe {
        esp_idf_sys::esp_deep_sleep(sleep_duration_us);
    }
}
