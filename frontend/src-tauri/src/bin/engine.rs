//! The engine without a window, for testing in a browser: PORT (default 17450) and DROPDL_DATA_ROOT set where it runs.
fn main() {
    let port: u16 = std::env::var("PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(17450);
    let engine = dropdl_lib::engine::Engine::start(dropdl_lib::core::config_root());
    dropdl_lib::start_server(engine, port).expect("port");
    println!("DropDL engine on http://127.0.0.1:{port}");
    loop { std::thread::sleep(std::time::Duration::from_secs(3600)); }
}
