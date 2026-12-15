//! AJA Corvid playback. The configured channel is one-based and independent.
//! The C ABI always requests multi-format routing for this output.
crate::sdi_out::device_output!(AjaCorvidOutput, AjaCorvid);
