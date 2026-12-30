//! Generic flasher core: profiles, wire v8 fetch, esptool adapter, validation.

pub mod esptool;
pub mod profile;
pub mod tool;
pub mod wire;

pub use esptool::{build_command, discover, run_command, Esptool, FlashEvent};
pub use profile::{
    profile, profile_exists, validate_images, validate_plan, DeviceProfile, FlashPlan,
    FlashProfile, ImagePlacement, ProtectedRange, SlotDef, SlotSource,
};
pub use tool::{discover as discover_tool, FlashTool};
pub use wire::FirmwareWire;
