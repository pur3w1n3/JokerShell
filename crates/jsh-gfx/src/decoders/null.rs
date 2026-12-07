//! 无解码器占位：组件缺失时让管线明确「不可用」，而不是假装能解。

use crate::types::{
    DecodeError, DecodedFrame, DecoderCaps, DecoderId, DegradeReason, EncodedFrame,
};

use super::VideoDecoder;

/// 永远失败的解码器；`reason` 记录为什么没有可用组件。
#[derive(Debug)]
pub struct UnavailableDecoder {
    reason: DegradeReason,
}

impl UnavailableDecoder {
    pub fn new(reason: DegradeReason) -> Self {
        Self { reason }
    }

    pub fn reason(&self) -> DegradeReason {
        self.reason
    }
}

impl VideoDecoder for UnavailableDecoder {
    fn id(&self) -> DecoderId {
        DecoderId::None
    }

    fn caps(&self) -> DecoderCaps {
        DecoderCaps::default()
    }

    fn decode(&mut self, _frame: &EncodedFrame<'_>) -> Result<DecodedFrame, DecodeError> {
        Err(DecodeError::Unavailable)
    }

    fn reset(&mut self) {}
}
