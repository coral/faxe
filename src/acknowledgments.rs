const URL: &str = "https://faxe.oblique.media/licenses";

pub fn open_page() -> Result<(), String> {
    crate::shell::open(URL)
        .map_err(|error| format!("Could not open acknowledgments in the default browser: {error}"))
}
