//! HAR files, which people import from other tools.
#![no_main]

use libfuzzer_sys::fuzz_target;
use oproxy::har::{Har, exchanges_to_har, exchanges_to_har_redacted, har_to_exchanges};

fn export_and_import(har: &Har) -> Har {
    let exchanges = har_to_exchanges(har);
    let exchanges = exchanges.into_iter().map(|e| (e.id.clone(), e)).collect();
    exchanges_to_har_redacted(&exchanges);
    let exported = serde_json::to_vec(&exchanges_to_har(&exchanges)).expect("exports are JSON");
    serde_json::from_slice(&exported).expect("oproxy reads its own exports")
}

fuzz_target!(|data: &[u8]| {
    if let Ok(har) = serde_json::from_slice::<Har>(data) {
        // What survives the first import must survive every later one.
        let once = export_and_import(&har);
        let twice = export_and_import(&once);
        assert_eq!(serde_json::to_value(&once).unwrap(), serde_json::to_value(&twice).unwrap());
    }
});
