//! The pieces of Droidloom's camera HAL that need no Android: camera
//! metadata, what each braun camera is described as, request settings and
//! 3A, braun's session protocol, preview conversion, the JPEG's orientation
//! and the cameras' device numbers as they come and go. The service binary in `droidloom-camera-service` puts them
//! behind `ICameraProvider`.

pub mod braun;
pub mod characteristics;
pub mod control;
pub mod exif;
pub mod frame;
pub mod metadata;
pub mod roster;
pub mod tags;
