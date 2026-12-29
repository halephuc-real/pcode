struct Example;

impl pcode_sdk::Commands for Example {
    fn invoke(index: u32) -> u32 {
        match index {
            0 => 42,
            #[cfg(feature = "test-budget")]
            2 => loop { core::hint::spin_loop() },
            _ => core::arch::wasm32::unreachable(),
        }
    }
}

pcode_sdk::export!(Example);
