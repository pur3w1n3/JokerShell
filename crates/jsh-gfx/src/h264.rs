//! H.264 码流的最小解析：判断一帧是否含 IDR（关键帧）。
//!
//! 解码器切换/复位后不能继续解 delta 帧，必须等到 IDR。这里只做 NAL 类型扫描，
//! 不解析 SPS/PPS 内容，输入来自不可信网络，所有读取都做边界检查。

/// NAL 单元类型：IDR slice。
const NAL_IDR: u8 = 5;

/// 判断 Annex B 或 AVCC（4 字节大端长度前缀）码流里是否含 IDR。
///
/// 两种格式都兼容（IronRDP 文档说明服务器可能发任意一种）；无法识别的
/// 数据按「不是关键帧」处理，调用方会丢弃到下一个可识别关键帧。
pub fn contains_idr(data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    if is_annex_b(data) {
        return annex_b_has_idr(data);
    }
    avcc_has_idr(data)
}

fn is_annex_b(data: &[u8]) -> bool {
    data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1])
}

/// 扫描起始码：`00 00 01` 或 `00 00 00 01`。
fn annex_b_has_idr(data: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let nal = i + 3;
            if nal < data.len() && data[nal] & 0x1f == NAL_IDR {
                return true;
            }
            i = nal;
        } else {
            i += 1;
        }
    }
    false
}

fn avcc_has_idr(data: &[u8]) -> bool {
    let mut offset = 0usize;
    while offset + 4 <= data.len() {
        let len = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]) as usize;
        offset += 4;
        if len == 0 || offset + len > data.len() {
            return false;
        }
        if data[offset] & 0x1f == NAL_IDR {
            return true;
        }
        offset += len;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annex_b_idr() {
        // SPS(7) + PPS(8) + IDR(5)，3 字节起始码。
        let data = [0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 4, 5];
        assert!(contains_idr(&data));
        // 4 字节起始码 + 非 IDR slice(1)。
        let delta = [0, 0, 0, 1, 0x41, 9, 9];
        assert!(!contains_idr(&delta));
    }

    #[test]
    fn avcc_idr() {
        let mut data = Vec::new();
        data.extend_from_slice(&3u32.to_be_bytes());
        data.extend_from_slice(&[0x67, 1, 2]);
        data.extend_from_slice(&2u32.to_be_bytes());
        data.extend_from_slice(&[0x65, 3]);
        assert!(contains_idr(&data));
        // 长度越界 → 安全判否。
        assert!(!contains_idr(&[0, 0, 0, 9, 0x65]));
    }

    #[test]
    fn empty_and_garbage() {
        assert!(!contains_idr(&[]));
        assert!(!contains_idr(&[1, 2, 3]));
    }
}
