#![no_std]
#![no_main]
#![feature(impl_trait_in_assoc_type)]

use bme280::i2c::AsyncBME280;

use esp_hal::time::Rate;
use esp_hal::timer::OneShotTimer;

use core::{net::Ipv4Addr, str::FromStr};

use embassy_executor::Spawner;
use embassy_net::Ipv4Cidr;
use embassy_net::{StackResources, StaticConfigV4};
use embassy_time::{Delay, Duration, Timer};

use esp_hal::gpio::{Flex, InputConfig, OutputConfig, Pull};
use esp_hal::i2c;
use esp_hal::{clock::CpuClock, rng::Rng, timer::timg::TimerGroup};

use picoserve::{AppRouter, AppWithStateBuilder};

use defmt::{debug, info};
use esp_hal::i2c::master::I2c;
use weather_station::http_server::server_with_actuator::{AppState,LedMutex,SharedLed};
use weather_station::http_server::server_with_actuator::AppProps;
use weather_station::network::dhcp::run_dhcp;
use weather_station::network::network_tasks::connection_ap;
use weather_station::network::network_tasks::net_task;
use weather_station::round_up;
use weather_station::sensors::dht11::Dht11;
use weather_station::{NormalizedMeasurments, TheChannel, TheHumidityChannel, make_static, to_kpa};

const GW_IP_ADDR_ENV: Option<&'static str> = Some("192.168.1.1");

const SSID: &str = match option_env!("SSID") {
    Some(ssid) => ssid,
    None => "WeatherStation",
};

const CONCURENT_WEB_TASKS:usize = 3;

const PASSWORD: Option<&str> = option_env!("PASSWORD");

const INTERVAL: Duration = Duration::from_millis(100);

use panic_rtt_target as _;
// use esp_alloc as _;
// use esp_backtrace as _;
// use esp_println as _;

#[esp_rtos::main]
async fn main(spawner: Spawner) {
    rtt_target::rtt_init_defmt!();
    esp_bootloader_esp_idf::esp_app_desc!();
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);

    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);
    esp_alloc::heap_allocator!(size: 64
         * 1024);

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    let rng = Rng::new();

    // THIS IS IMPORTANT FOR WIFI AND BLE: You MUST start the scheduler
    // before initializing the radio!
    esp_rtos::start(timg0.timer0, peripherals.FROM_CPU_INTR0);

    
    let access_point_config = if let Some(password) = PASSWORD {
        esp_radio::wifi::Config::AccessPoint(
            esp_radio::wifi::ap::AccessPointConfig::default()
                .with_ssid(SSID.try_into().unwrap())
                .with_authentication(
                    esp_radio::wifi::AuthenticationMethodConfig::WpaWpa2Personal(password.try_into().unwrap()),
                ),
        )
    } else {
        esp_radio::wifi::Config::AccessPoint(
            esp_radio::wifi::ap::AccessPointConfig::default().with_ssid(SSID.try_into().unwrap()),
        )
    };

    info!("Starting wifi");
    let device = esp_radio::wifi::Interface::access_point();
    let controller = esp_radio::wifi::WifiController::new(
        peripherals.WIFI,
        esp_radio::wifi::ControllerConfig::default().with_initial_config(access_point_config),
    )
    .unwrap();
    info!("Wifi started!");

    let mut delay = Delay;
    // I2C0 conflicts with wifi in esp32

    let mut dht11_pin = Flex::new(peripherals.GPIO4);
    dht11_pin.apply_output_config(
        &OutputConfig::default()
            .with_drive_mode(esp_hal::gpio::DriveMode::OpenDrain)
            .with_drive_strength(esp_hal::gpio::DriveStrength::_40mA)
            .with_pull(Pull::Up),
    );
    dht11_pin.apply_input_config(&InputConfig::default().with_pull(Pull::Up));
    dht11_pin.set_output_enable(true);
    dht11_pin.set_input_enable(true);

    let dht11 = Dht11::new(dht11_pin);

    let i2c0 = I2c::new(
        peripherals.I2C0,
        i2c::master::Config::default().with_frequency(Rate::from_khz(400)),
    )
    .unwrap()
    .with_sda(peripherals.GPIO8)
    .with_scl(peripherals.GPIO9)
    .into_async();
    // I use BMP280, it is similar, except humidity

    let mut bme280 = AsyncBME280::new_primary(i2c0);
    bme280.init(&mut delay).await.unwrap();

    let gw_ip_addr_str = GW_IP_ADDR_ENV.unwrap_or("192.168.2.1");
    let gw_ip_addr = Ipv4Addr::from_str(gw_ip_addr_str).expect("failed to parse gateway ip");

    let config = embassy_net::Config::ipv4_static(StaticConfigV4 {
        address: Ipv4Cidr::new(gw_ip_addr, 24),
        gateway: Some(gw_ip_addr),
        dns_servers: Default::default(),
    });

    let seed = (rng.random() as u64) << 32 | rng.random() as u64;

    // Init network stack
    let (stack, runner) = embassy_net::new(
        device,
        config,
        make_static!(StackResources<8>, StackResources::<8>::new()),
        seed,
    );

    spawner.spawn(connection_ap(controller).unwrap());
    spawner.spawn(net_task(runner).unwrap());
    spawner.spawn(run_dhcp(stack, gw_ip_addr_str).unwrap());

    loop {
        if stack.is_link_up() {
            break;
        }
        Timer::after(Duration::from_millis(500)).await;
    }

    info!("DHCP is enabled so there's no need to configure a static IP, just in case:");
    while !stack.is_config_up() {
        Timer::after(Duration::from_millis(100)).await
    }
    stack
        .config_v4()
        .inspect(|c| debug!("ipv4 config: {:?}", c));

    let channel = make_static!(TheChannel, TheChannel::new());
    let server_receiver = channel.receiver();
    let data_sender = channel.sender();

    let humidity_channel = make_static!(TheHumidityChannel, TheHumidityChannel::new());
    let humidity_receiver = humidity_channel.receiver();
    let humidity_sender = humidity_channel.sender();



    let led = esp_hal::gpio::Output::new(peripherals.GPIO3, esp_hal::gpio::Level::Low, OutputConfig::default());
    let shared_led = SharedLed(make_static!(LedMutex, embassy_sync::mutex::Mutex::new(led)));

    let app = make_static!(AppRouter<AppProps>, AppProps.build_app());

    let config = make_static!(
        picoserve::Config,
        picoserve::Config::new(picoserve::Timeouts {
            start_read_request: Duration::from_secs(5),
            persistent_start_read_request: Duration::from_secs(1),
            read_request: Duration::from_secs(1),
            write: Duration::from_secs(1),
        })
        .keep_connection_alive()
    );
    for id in 0..CONCURENT_WEB_TASKS {
        spawner.spawn(web_task(id,stack, app, config, AppState::new(server_receiver,shared_led)).unwrap());
    }

    let timg1 = TimerGroup::new(peripherals.TIMG1);
    let one_shot = OneShotTimer::new(timg1.timer0).into_async();
    spawner.spawn(
        weather_station::sensors::measure_humidity::measure_humidity(
            dht11,
            one_shot,
            humidity_sender,
        )
        .unwrap(),
    );
    let mut humidity = 0.0f32;
    loop {
        info!("Measurments");

        let measurments = bme280.measure(&mut delay).await;

        if let Ok(received_humidity) = humidity_receiver.try_receive()
            && received_humidity <= 100.0
        {
            humidity = round_up(received_humidity);
        }
        // Todo error handling

        if let Ok(measurments) = measurments {
            // debug!("measurments {:?}",measurments);
            let normalized = NormalizedMeasurments {
                pressure: round_up(to_kpa(measurments.pressure)),
                humidity,
                temperature: round_up(measurments.temperature),
            };

            data_sender.send(normalized).await;
        }
        Timer::after(INTERVAL).await;
    }
}
#[embassy_executor::task(pool_size = CONCURENT_WEB_TASKS)]
pub async fn web_task(
    _id: usize,
    stack: embassy_net::Stack<'static>,
    app: &'static AppRouter<AppProps>,
    config: &'static picoserve::Config,
    state: AppState,
) -> ! {
    let port = 80;
    let mut tcp_rx_buffer = [0; 1024];
    let mut tcp_tx_buffer = [0; 1024];
    let mut http_buffer = [0; 2048];

    picoserve::Server::new(&app.shared().with_state(state), config, &mut http_buffer)
        .listen_and_serve(0, stack, port, &mut tcp_rx_buffer, &mut tcp_tx_buffer)
        .await
        .into_never()
}
