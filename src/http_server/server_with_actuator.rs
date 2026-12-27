use core::fmt::Write;

use defmt::println;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use esp_hal::gpio::Output;
use heapless::String;
use picoserve::AppRouter;
use picoserve::AppWithStateBuilder;
use picoserve::extract::State;

use picoserve::response::DebugValue;
use picoserve::routing::get;
use picoserve::routing::post;

use crate::ServerReceiver;
pub type LedMutex = Mutex<CriticalSectionRawMutex, Output<'static>>;

#[derive(Clone, Copy)]
pub struct SharedLed(pub &'static LedMutex);

impl picoserve::extract::FromRef<AppState> for SharedLed {
    fn from_ref(state: &AppState) -> Self {
        state.shared_led
    }
}

impl picoserve::extract::FromRef<AppState> for ServerReceiver {
    fn from_ref(input: &AppState) -> Self {
        input.receiver
    }
}

pub struct AppState {
    receiver: ServerReceiver,
    shared_led: SharedLed,
}

impl AppState {
    pub fn new(receiver: ServerReceiver, shared_led: SharedLed) -> Self {
        Self {
            receiver,
            shared_led,
        }
    }
}

pub struct AppProps;

impl AppWithStateBuilder for AppProps {
    type State = AppState;
    type PathRouter = impl picoserve::routing::PathRouter<AppState>;
    fn build_app(self) -> picoserve::Router<Self::PathRouter, Self::State> {
      
        picoserve::Router::new()
            .route(
                "/",
                get(move |State(receiver): State<ServerReceiver>| async move {
                    let mut message = String::<200>::new();
                    let measturments = receiver.receive().await;
                    println!("{:?}", measturments);
                    message.clear();
                    writeln!(
                        &mut message,
                        r#"{{
                        "pressure": {},
                        "humidity": {},
                        "temperature":{}
                }}"#,
                        measturments.pressure, measturments.humidity, measturments.temperature,
                    )
                    .unwrap();
                    message
                }),
            )
            .route(
                ("/set_actuator", picoserve::routing::parse_path_segment::<bool>()),
                post(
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
        
    }
}

#[embassy_executor::task]
pub async fn web_task(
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
