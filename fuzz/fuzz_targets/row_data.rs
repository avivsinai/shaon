#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    provider_hilan::attendance::properties::check_raw_row_data_or_empty(data);
});
