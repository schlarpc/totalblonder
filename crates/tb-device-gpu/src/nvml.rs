//! How busy the card's video decoder is, from NVIDIA's management library (`libnvidia-ml.so.1`,
//! which comes with the driver, as `libcuda.so.1` does).
//!
//! A decoder that is asked for more than it has gives no warning in the pictures: each comes
//! out as early as ever until the one that comes too late (measured on nixark with 50 inputs:
//! the time to spare stayed at 350 ms and more at 40, 41 and 42 inputs on the card, and fell to
//! 20 ms within seconds of the 42nd). Its utilization does say it: 89 % at 40 inputs, 92 % at
//! 41, 93 to 98 % at 42. So whoever decides whether another input goes to the card reads this.
//!
//! Only on a machine with one NVIDIA card: the library numbers the cards by their place on
//! the bus and CUDA by their speed, and a reading of the wrong card is worse than none.

use std::ffi::{c_int, c_uint, c_void};

type Device = *mut c_void;
type GetUse = unsafe extern "C" fn(Device, *mut c_uint, *mut c_uint) -> c_int;

/// The video decoder's utilization of the machine's one NVIDIA card.
pub struct DecoderUse {
    device: Device,
    get: GetUse,
    shutdown: unsafe extern "C" fn() -> c_int,
    _lib: libloading::Library,
}

// SAFETY: the library's functions may be called from any thread (NVML is thread-safe by its
// documentation), and the device handle is an opaque value that stays valid until
// `nvmlShutdown`, which only `Drop` calls.
unsafe impl Send for DecoderUse {}
// SAFETY: as for `Send`: `percent` calls one thread-safe function with the handle.
unsafe impl Sync for DecoderUse {}

impl std::fmt::Debug for DecoderUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DecoderUse")
    }
}

impl DecoderUse {
    /// Loads the library and finds the card. An error says why there is no reading (no
    /// library, no card, more than one card).
    pub fn open() -> Result<Self, String> {
        let mut errors = String::new();
        let mut lib = None;
        for name in tb_driver_path::candidates(&["libnvidia-ml.so.1"]) {
            let name = name.as_os_str();
            // SAFETY: loading the library runs its initializers, which have no
            // preconditions; it is the vendor's management library or absent.
            match unsafe { libloading::Library::new(name) } {
                Ok(l) => {
                    lib = Some(l);
                    break;
                }
                Err(e) => errors.push_str(&format!(
                    "{}: {}; ",
                    name.display(),
                    crate::runtime::load_error(&e)
                )),
            }
        }
        let lib = lib.ok_or(errors)?;
        // SAFETY: (the five lookups) each symbol is a function of NVML with this signature
        // (nvml.h: nvmlInit_v2(void), nvmlShutdown(void), nvmlDeviceGetCount_v2(unsigned *),
        // nvmlDeviceGetHandleByIndex_v2(unsigned, nvmlDevice_t *),
        // nvmlDeviceGetDecoderUtilization(nvmlDevice_t, unsigned *, unsigned *); all return
        // nvmlReturn_t, an int enum, 0 for success); the pointers are used only while `lib`
        // lives, which the value returned guarantees by owning it.
        let (init, shutdown, count, handle, get) = unsafe {
            let f = |e: libloading::Error| e.to_string();
            (
                *lib.get::<unsafe extern "C" fn() -> c_int>(b"nvmlInit_v2\0")
                    .map_err(f)?,
                *lib.get::<unsafe extern "C" fn() -> c_int>(b"nvmlShutdown\0")
                    .map_err(f)?,
                *lib.get::<unsafe extern "C" fn(*mut c_uint) -> c_int>(b"nvmlDeviceGetCount_v2\0")
                    .map_err(f)?,
                *lib.get::<unsafe extern "C" fn(c_uint, *mut Device) -> c_int>(
                    b"nvmlDeviceGetHandleByIndex_v2\0",
                )
                .map_err(f)?,
                *lib.get::<GetUse>(b"nvmlDeviceGetDecoderUtilization\0")
                    .map_err(f)?,
            )
        };
        // SAFETY: nvmlInit_v2 is the first call and takes nothing.
        let r = unsafe { init() };
        if r != 0 {
            return Err(format!("nvmlInit_v2: {r}"));
        }
        let (mut n, mut device): (c_uint, Device) = (0, std::ptr::null_mut());
        // SAFETY: the library is initialized; the out-pointers are to locals.
        let found = unsafe {
            match count(&mut n) {
                // TODO: one card only. With more, the card CUDA uses has to be found by its UUID
                // (cuDeviceGetUuid, nvmlDeviceGetHandleByUUID), and the governor is back to trying
                // until then. Nothing reads the decoder of an AMD card either.
                0 if n == 1 => match handle(0, &mut device) {
                    0 => Ok(()),
                    r => Err(format!("nvmlDeviceGetHandleByIndex_v2: {r}")),
                },
                0 => Err(format!("{n} cards: which one CUDA uses is not known here")),
                r => Err(format!("nvmlDeviceGetCount_v2: {r}")),
            }
        };
        if let Err(e) = found {
            // SAFETY: the library was initialized above and nothing else uses it.
            unsafe { shutdown() };
            return Err(e);
        }
        Ok(Self {
            device,
            get,
            shutdown,
            _lib: lib,
        })
    }

    /// The share of the last sampling period (a fraction of a second) in which the decoder
    /// was at work, in percent. `None` when the driver has no reading.
    pub fn percent(&self) -> Option<u32> {
        let (mut used, mut period): (c_uint, c_uint) = (0, 0);
        // SAFETY: the handle is the library's own, valid until `nvmlShutdown` (in `Drop`);
        // the out-pointers are to locals.
        (unsafe { (self.get)(self.device, &mut used, &mut period) } == 0).then_some(used.min(100))
    }
}

impl Drop for DecoderUse {
    fn drop(&mut self) {
        // SAFETY: the library was initialized by `open` and the handle is not used again.
        unsafe { (self.shutdown)() };
    }
}
