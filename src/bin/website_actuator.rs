#![no_std]
#![no_main]
#![feature(impl_trait_in_assoc_type)]

use core::{net::Ipv4Addr, str::FromStr};

use embassy_executor::Spawner;
use embassy_net::{Ipv4Cidr, Stack, StackResources, StaticConfigV4};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, mutex::Mutex};

use defmt::info;
use defmt::println;

use esp_hal::{
    clock::CpuClock,
    gpio::{Level, Output, OutputConfig},
    rng::Rng,
    timer::timg::TimerGroup,
};

use picoserve::{
    AppBuilder, AppRouter,
    extract::State,
    make_static,
    response::{DebugValue, File},
    routing::{PathRouter, get, parse_path_segment},
};

use panic_rtt_target as _;
const GW_IP_ADDR_ENV: Option<&'static str> = Some("192.168.1.1");

const SSID: &str = match option_env!("SSID") {
    Some(ssid) => ssid,
    None => "WeatherStation",
};

const PASSWORD: Option<&str> = option_env!("PASSWORD");

const WEB_TASK_POOL_SIZE: usize = 8;

// led could be an actuator

type LedMutex = Mutex<CriticalSectionRawMutex, Output<'static>>;

#[derive(Clone, Copy)]
struct SharedLed(&'static LedMutex);

struct AppState {
    shared_led: SharedLed,
}

impl picoserve::extract::FromRef<AppState> for SharedLed {
    fn from_ref(state: &AppState) -> Self {
        state.shared_led
    }
}

struct AppProps {
    state: AppState,
}

impl AppBuilder for AppProps {
    type PathRouter = impl PathRouter;

    fn build_app(self) -> picoserve::Router<Self::PathRouter> {
        let Self { state } = self;

        picoserve::Router::from_service(
            const {
                picoserve::response::Directory {
                    files: &[
                        ("", File::html(include_str!("website/index.html"))),
                        ("index.css", File::css(include_str!("website/index.css"))),
                        (
                            "index.js",
                            File::javascript(include_str!("website/index.js")),
                        ),
                        (
                            "Thanks.html",
                            File::html(include_str!("website/Thanks.html")),
                        ),
                    ],
                    sub_directories: &[],
                }
            },
        )
        .route(
            ("/set_actuator", parse_path_segment()),
            get(
                |led_is_on: bool, State(SharedLed(led)): State<SharedLed>| async move {
                    println!("Setting led to {}", if led_is_on { "ON" } else { "OFF" });
                    let mut led = led.lock().await;
                    if !led_is_on {
                        //inverted logic for some reason
                        led.set_high();
                    } else {
                        led.set_low();
                    }
                    DebugValue(led_is_on)
                },
            ),
        )
        .with_state(state)
    }
}

static CONFIG: picoserve::Config = picoserve::Config::const_default().keep_connection_alive();

#[embassy_executor::task(pool_size = WEB_TASK_POOL_SIZE)]
async fn web_task(task_id: usize, stack: Stack<'static>, app: &'static AppRouter<AppProps>) -> ! {
    let port = 80;
    let mut tcp_rx_buffer = [0; 1024];
    let mut tcp_tx_buffer = [0; 1024];
    let mut http_buffer = [0; 2048];

    picoserve::Server::new(app, &CONFIG, &mut http_buffer)
        .listen_and_serve(task_id, stack, port, &mut tcp_rx_buffer, &mut tcp_tx_buffer)
        .await
        .into_never()
}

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
                    esp_radio::wifi::AuthenticationMethodConfig::WpaWpa2Personal(
                        password.try_into().unwrap(),
                    ),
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

    // GPIO2 is the standard built-in LED pin on most ESP32 boards
    let led = Output::new(peripherals.GPIO8, Level::Low, OutputConfig::default());
    let shared_led = SharedLed(make_static!(LedMutex, Mutex::new(led)));

    let seed = (rng.random() as u64) << 32 | rng.random() as u64;

    let gw_ip_addr_str = GW_IP_ADDR_ENV.unwrap_or("192.168.2.1");

    let gw_ip_addr = Ipv4Addr::from_str(gw_ip_addr_str).expect("failed to parse gateway ip");
    let config = embassy_net::Config::ipv4_static(StaticConfigV4 {
        address: Ipv4Cidr::new(gw_ip_addr, 24),
        gateway: Some(gw_ip_addr),
        dns_servers: Default::default(),
    });
    // Init network stack
    let (stack, runner) = embassy_net::new(
        device,
        config,
        make_static!(StackResources<64>, StackResources::<64>::new()),
        seed,
    );

    spawner.spawn(weather_station::network::network_tasks::connection_ap(controller).unwrap());
    spawner.spawn(weather_station::network::network_tasks::net_task(runner).unwrap());
    spawner
        .spawn(weather_station::network::dhcp::run_dhcp(stack, GW_IP_ADDR_ENV.unwrap()).unwrap());

    let app = make_static!(
        AppRouter<AppProps>,
        AppProps {
            state: AppState { shared_led }
        }
        .build_app()
    );

    for task_id in 0..WEB_TASK_POOL_SIZE {
        spawner.spawn(web_task(task_id, stack, app).unwrap());
    }
}
