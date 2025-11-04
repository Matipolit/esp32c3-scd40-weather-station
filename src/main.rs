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

// use esp32_nimble::{
//     enums::{ConnMode, DiscMode},
//     BLEAdvertisementData, BLEDevice,
// };

use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::mqtt::client::{EspMqttClient, MqttClientConfiguration, QoS};
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use esp_idf_svc::wifi::{BlockingWifi, ClientConfiguration, Configuration, EspWifi};

// WiFi Configuration - Loaded from .env file at compile time
const WIFI_SSID: &str = env!("WIFI_SSID");
const WIFI_PASSWORD: &str = env!("WIFI_PASSWORD");

// MQTT Configuration - Loaded from .env file at compile time
const MQTT_BROKER_URL: &str = env!("MQTT_BROKER_URL");

const MQTT_TOPIC_BINARY: &str = "sensors/scd40/binary";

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

fn connect_wifi(wifi: &mut BlockingWifi<EspWifi<'static>>) -> Result<()> {
    info!("Connecting to WiFi with SSID: {}", WIFI_SSID);

    wifi.start()?;
    wifi.connect()?;
    wifi.wait_netif_up()?;

    let ip_info = wifi.wifi().sta_netif().get_ip_info()?;

    info!("✓Connected to WiFi!");
    info!(" IP Address:  {}", ip_info.ip);
    info!(" Gateway:     {}", ip_info.subnet.gateway);
    info!(" Subnet Mask: {}", ip_info.subnet.mask);
    Ok(())
}

// Binary payload format version
const PAYLOAD_VERSION: u8 = 1;

/// Creates a compact binary payload from sensor data
///
/// Format (8 bytes total):
/// - Byte 0: Version (1)
/// - Byte 1: Reserved/Flags (0)
/// - Bytes 2-3: CO2 in ppm (u16, big-endian, range 0-65535)
/// - Bytes 4-5: Temperature in 0.01°C (i16, big-endian, e.g., 2550 = 25.50°C)
/// - Bytes 6-7: Humidity in 0.01% (u16, big-endian, e.g., 4523 = 45.23%)
fn create_binary_payload(co2: u16, temperature: f32, humidity: f32) -> [u8; 8] {
    let temp_scaled = (temperature * 100.0) as i16;
    let hum_scaled = (humidity * 100.0) as u16;

    [
        PAYLOAD_VERSION,            // Version
        0,                          // Reserved/flags
        (co2 >> 8) as u8,           // CO2 high byte
        (co2 & 0xFF) as u8,         // CO2 low byte
        (temp_scaled >> 8) as u8,   // Temperature high byte
        (temp_scaled & 0xFF) as u8, // Temperature low byte
        (hum_scaled >> 8) as u8,    // Humidity high byte
        (hum_scaled & 0xFF) as u8,  // Humidity low byte
    ]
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

            // Initialize Wifi
            let sys_loop = EspSystemEventLoop::take()?;
            let nvs = EspDefaultNvsPartition::take()?;

            let mut wifi = BlockingWifi::wrap(
                EspWifi::new(peripherals.modem, sys_loop.clone(), Some(nvs))?,
                sys_loop,
            )?;

            wifi.set_configuration(&Configuration::Client(ClientConfiguration {
                ssid: WIFI_SSID.try_into().unwrap(),
                password: WIFI_PASSWORD.try_into().unwrap(),
                auth_method: esp_idf_svc::wifi::AuthMethod::WPA2Personal,
                ..Default::default()
            }))?;

            match connect_wifi(&mut wifi) {
                Ok(_) => {
                    info!("Connected to WiFi");
                }
                Err(err) => {
                    blink_led(&mut led, 3);
                    bail!("✗ Failed to connect to WiFi: {:?}", err);
                }
            }

            let mqtt_config = MqttClientConfiguration::default();

            let (mut mqtt_client, mut mqtt_conn) =
                EspMqttClient::new(MQTT_BROKER_URL, &mqtt_config)?;

            info!("✓ MQTT client created, attempting to connect...");

            std::thread::spawn(move || {
                while let Ok(event) = mqtt_conn.next() {
                    match event.payload() {
                        esp_idf_svc::mqtt::client::EventPayload::Connected(_) => {
                            info!("✓ MQTT connected to broker")
                        }
                        esp_idf_svc::mqtt::client::EventPayload::Disconnected => {
                            info!("✗ MQTT disconnected")
                        }
                        esp_idf_svc::mqtt::client::EventPayload::Error(err) => {
                            info!("✗ MQTT error: {:?}", err)
                        }
                        _ => {}
                    }
                }
            });

            FreeRtos::delay_ms(2000);

            info!("Publishing sensor data to MQTT...");

            let binary_payload = create_binary_payload(data.co2, data.temperature, data.humidity);

            info!(
                "Binary payload (8 bytes): {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x}",
                binary_payload[0],
                binary_payload[1],
                binary_payload[2],
                binary_payload[3],
                binary_payload[4],
                binary_payload[5],
                binary_payload[6],
                binary_payload[7]
            );

            match mqtt_client.publish(MQTT_TOPIC_BINARY, QoS::AtLeastOnce, false, &binary_payload) {
                Ok(_) => info!("✓ Binary payload published successfully"),
                Err(e) => info!("⚠ Failed to publish binary payload: {}", e),
            }

            FreeRtos::delay_ms(2000);

            info!("✓ MQTT message published successfully");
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
