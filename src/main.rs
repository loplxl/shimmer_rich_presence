use discord_rich_presence::{
	activity,
	DiscordIpc,
	DiscordIpcClient
};
use std::{
	fs::{
		File,
	},
	thread,
	time::Duration
};
use serde::{Serialize, Deserialize};
use std::path::PathBuf;

const APPID: &str = "1576022009857581127";
const REAPPLY_CD_SECONDS: u64 = 15;

fn sleep(secs: u64) {
	thread::sleep(Duration::from_secs(secs))
}

#[cfg(target_os = "windows")]
fn hide_console() {
    const SW_HIDE: i32 = 0;
    unsafe {
        let hwnd = winapi::um::wincon::GetConsoleWindow();

        if !hwnd.is_null() {
            winapi::um::winuser::ShowWindow(hwnd, SW_HIDE);
        }
    }
}

fn main() {
    #[cfg(target_os = "windows")]
    hide_console();
    let (rp_state, rp_details, rp_button) = get_config();

    loop {
        let mut client = DiscordIpcClient::new(APPID);

        if client.connect().is_ok() {
            loop {
                let payload = activity::Activity::new()
                    .state(&rp_state)
                    .details(&rp_details)
                    .buttons(vec![
                        activity::Button::new(
                            &rp_button,
                            "https://discord.gg/Tgc4Ka4FQ7"
                        )
                    ]);

                if client.set_activity(payload).is_err() {
                    break;
                }

                sleep(REAPPLY_CD_SECONDS);
            }

            let _ = client.close();
        }

        sleep(REAPPLY_CD_SECONDS);
    }
}


fn config_file_path() -> PathBuf {
    dirs::data_local_dir().map(|dir| dir.join("shimmer_rich_presence").join("config.json")).expect("CRITICAL | Could not find config file path")
}

#[derive(Serialize, Deserialize)]
struct RichPresenceConfig {
	state: String,
	details: String,
	button: String
}

fn get_config() -> (String, String, String) {
	let file: File = File::open(config_file_path()).expect("CRITICAL | Could not open config_path");	
	let config: RichPresenceConfig = serde_json::from_reader(file).expect("CRITICAL | Could not parse config file");
	(config.state, config.details, config.button)
}
