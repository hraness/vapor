//! A bounded, import-free integer WebAssembly compute kernel.
use wasmi::{
    Config, Engine, Instance, Linker, Module, Store, StoreLimits, StoreLimitsBuilder, Val,
};

pub struct WasmComputeInstance {
    store: Store<StoreLimits>,
    instance: Instance,
}
impl WasmComputeInstance {
    pub fn instantiate(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > 64 * 1024 {
            return Err("WASM exceeds 64 KiB".into());
        }
        let mut config = Config::default();
        config.consume_fuel(true);
        let engine = Engine::new(&config);
        let module = Module::new(&engine, bytes).map_err(|e| e.to_string())?;
        if module.imports().next().is_some() {
            return Err("WASM imports are disabled".into());
        }
        let limits = StoreLimitsBuilder::new()
            .memory_size(1024 * 1024)
            .memories(1)
            .tables(1)
            .table_elements(512)
            .instances(1)
            .build();
        let mut store = Store::new(&engine, limits);
        store.limiter(|limits| limits);
        store.set_fuel(40000).map_err(|e| e.to_string())?;
        let instance = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .and_then(|pre| pre.start(&mut store))
            .map_err(|e| e.to_string())?;
        Ok(Self { store, instance })
    }
    pub fn call(&mut self, name: &str, args: &[i32]) -> Result<i32, String> {
        let f = self
            .instance
            .get_func(&self.store, name)
            .ok_or("unknown WASM function")?;
        let inputs = args.iter().map(|i| Val::I32(*i)).collect::<Vec<_>>();
        let mut out = [Val::I32(0)];
        f.call(&mut self.store, &inputs, &mut out)
            .map_err(|e| e.to_string())?;
        out[0].i32().ok_or_else(|| "expected i32 result".into())
    }
}
