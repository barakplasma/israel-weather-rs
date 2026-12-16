//! Throwaway probe: makes one HTTPS request with reqwest and prints OK or FAIL.
//! `.github/workflows/android-tls-check.yml` builds it for Android with each TLS backend.

fn main() {
    let url = std::env::args().nth(1).unwrap_or_else(|| "https://ims.gov.il/".into());
    match reqwest::blocking::get(&url) {
        Ok(r) => println!("OK {} -> {}", url, r.status()),
        Err(e) => {
            println!("FAIL {url}: {e:?}");
            std::process::exit(1);
        }
    }
}
