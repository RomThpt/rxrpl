use serde_json::{Map, Value};

use super::definitions;
use super::field_id;
use crate::error::CodecError;

enum WireIssue<'a> {
    Xrp,
    Iou {
        currency: &'a [u8],
        issuer: &'a [u8],
    },
    Mpt {
        issuer: &'a [u8],
        sequence: u32,
    },
}

/// Binary parser for XRPL objects.
pub struct BinaryParser<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BinaryParser<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    fn read_bytes(&mut self, n: usize) -> Result<&'a [u8], CodecError> {
        if self.pos + n > self.data.len() {
            return Err(CodecError::UnexpectedEnd);
        }
        let slice = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, CodecError> {
        let bytes = self.read_bytes(1)?;
        Ok(bytes[0])
    }

    fn read_u16(&mut self) -> Result<u16, CodecError> {
        let bytes = self.read_bytes(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn read_u32(&mut self) -> Result<u32, CodecError> {
        let bytes = self.read_bytes(4)?;
        Ok(u32::from_be_bytes(bytes.try_into().unwrap()))
    }

    fn read_u64(&mut self) -> Result<u64, CodecError> {
        let bytes = self.read_bytes(8)?;
        Ok(u64::from_be_bytes(bytes.try_into().unwrap()))
    }

    fn read_vl_length(&mut self) -> Result<usize, CodecError> {
        let b1 = self.read_u8()? as usize;
        if b1 <= 192 {
            Ok(b1)
        } else if b1 <= 240 {
            let b2 = self.read_u8()? as usize;
            Ok(193 + ((b1 - 193) << 8) + b2)
        } else if b1 <= 254 {
            let b2 = self.read_u8()? as usize;
            let b3 = self.read_u8()? as usize;
            Ok(12481 + ((b1 - 241) << 16) + (b2 << 8) + b3)
        } else {
            Err(CodecError::UnexpectedEnd)
        }
    }

    /// Read a variable-length-prefixed blob (length header + that many bytes).
    pub fn read_vl_blob(&mut self) -> Result<Vec<u8>, CodecError> {
        let len = self.read_vl_length()?;
        Ok(self.read_bytes(len)?.to_vec())
    }

    /// Walk the top-level fields of a serialized STObject and return the raw
    /// on-wire value bytes (without the field-id header) of the field whose
    /// header matches `(want_type, want_field)`, or `None` if it is absent.
    pub fn extract_field_value(
        &mut self,
        want_type: i32,
        want_field: i32,
    ) -> Result<Option<Vec<u8>>, CodecError> {
        while self.remaining() > 0 {
            let (type_code, field_code, consumed) =
                field_id::decode_field_id(&self.data[self.pos..])?;
            self.pos += consumed;
            if (type_code == 14 || type_code == 15) && field_code == 1 {
                break; // Object/Array end marker
            }
            let value_start = self.pos;
            self.skip_field(type_code)?;
            if type_code == want_type && field_code == want_field {
                return Ok(Some(self.data[value_start..self.pos].to_vec()));
            }
        }
        Ok(None)
    }

    /// Parse a complete XRPL binary object into JSON.
    pub fn parse_object(&mut self) -> Result<Value, CodecError> {
        let mut map = Map::new();

        while self.remaining() > 0 {
            let (type_code, field_code, consumed) =
                field_id::decode_field_id(&self.data[self.pos..])?;
            self.pos += consumed;

            // Check for object/array end markers
            if type_code == 14 && field_code == 1 {
                break; // ObjectEndMarker
            }
            if type_code == 15 && field_code == 1 {
                break; // ArrayEndMarker
            }

            let Some(def) = definitions::get_field_by_header(type_code, field_code) else {
                // Skip unknown fields gracefully instead of failing.
                self.skip_field(type_code)?;
                continue;
            };

            let value = self.parse_field_value(&def.field_type, &def.name)?;
            map.insert(def.name.clone(), value);
        }

        Ok(Value::Object(map))
    }

    /// Skip over a field whose type_code is known but whose field definition
    /// is missing from definitions.json (e.g. newer amendment fields).
    fn skip_field(&mut self, type_code: i32) -> Result<(), CodecError> {
        match type_code {
            1 => {
                self.read_bytes(2)?;
            } // UInt16
            2 => {
                self.read_bytes(4)?;
            } // UInt32
            3 => {
                self.read_bytes(8)?;
            } // UInt64
            10 => {
                self.read_bytes(4)?;
            } // Int32
            4 => {
                self.read_bytes(16)?;
            } // Hash128
            5 | 29 => {
                self.read_bytes(32)?;
            } // Hash256, UInt256
            6 => {
                // Amount
                let raw = self.read_u64()?;
                if raw & 0x8000_0000_0000_0000 != 0 {
                    // IOU: currency + issuer
                    self.read_bytes(40)?; // 20-byte currency + 20-byte issuer
                } else if raw & 0x2000_0000_0000_0000 != 0 {
                    // MPT: the first eight bytes contain marker + seven value bytes.
                    self.read_bytes(25)?; // final value byte + 24-byte issuance ID
                }
            }
            7 | 8 | 19 => {
                // Blob, AccountID, Vector256
                let len = self.read_vl_length()?;
                self.read_bytes(len)?;
            }
            9 => {
                self.read_bytes(12)?;
            } // Number (int64 mantissa + int32 exponent)
            14 => {
                // STObject: skip until ObjectEndMarker
                loop {
                    if self.remaining() == 0 {
                        break;
                    }
                    let (tc, fc, consumed) = field_id::decode_field_id(&self.data[self.pos..])?;
                    self.pos += consumed;
                    if tc == 14 && fc == 1 {
                        break;
                    } // ObjectEndMarker
                    self.skip_field(tc)?;
                }
            }
            15 => {
                // STArray: skip until ArrayEndMarker
                loop {
                    if self.remaining() == 0 {
                        break;
                    }
                    let (tc, fc, consumed) = field_id::decode_field_id(&self.data[self.pos..])?;
                    self.pos += consumed;
                    if tc == 15 && fc == 1 {
                        break;
                    } // ArrayEndMarker
                    // Each array element is an STObject wrapper
                    self.skip_field(14)?;
                }
            }
            16 => {
                self.read_bytes(1)?;
            } // UInt8
            17 | 20 => {
                self.read_bytes(20)?;
            } // Hash160, UInt160
            18 => {
                // PathSet: skip until end marker 0x00
                loop {
                    if self.remaining() == 0 {
                        break;
                    }
                    let type_byte = self.read_u8()?;
                    if type_byte == 0x00 {
                        break;
                    }
                    if type_byte == 0xFF {
                        continue;
                    } // path separator
                    if type_byte & 0x01 != 0 {
                        self.read_bytes(20)?;
                    } // account
                    if type_byte & 0x10 != 0 {
                        self.read_bytes(20)?;
                    } // currency
                    if type_byte & 0x20 != 0 {
                        self.read_bytes(20)?;
                    } // issuer
                }
            }
            21 | 22 => {
                self.read_bytes(24)?;
            } // Hash192, UInt192
            23 => {
                self.read_bytes(28)?;
            } // UInt224
            24 => {
                self.read_issue()?;
            }
            25 => {
                // XChainBridge contains two inline (VL AccountID, STIssue) pairs.
                for _ in 0..2 {
                    self.skip_field(8)?;
                    self.read_issue()?;
                }
            }
            26 => {
                self.read_bytes(20)?;
            } // Currency
            27 => {
                self.read_bytes(48)?;
            } // UInt384
            28 => {
                self.read_bytes(64)?;
            } // UInt512
            30 => {
                self.read_bytes(12)?;
            } // UInt96
            _ => {
                return Err(CodecError::UnsupportedType(format!(
                    "cannot skip unknown type_code={type_code}"
                )));
            }
        }
        Ok(())
    }

    fn parse_field_value(
        &mut self,
        field_type: &str,
        field_name: &str,
    ) -> Result<Value, CodecError> {
        match field_type {
            "UInt8" => {
                let v = self.read_u8()?;
                Ok(Value::Number(v.into()))
            }
            "UInt16" => {
                let v = self.read_u16()?;
                // Convert known enum types to names
                match field_name {
                    "TransactionType" => {
                        if let Some(name) = definitions::get_transaction_type_name(v as i32) {
                            Ok(Value::String(name.to_string()))
                        } else {
                            Ok(Value::Number(v.into()))
                        }
                    }
                    "LedgerEntryType" => {
                        if let Some(name) = definitions::get_ledger_entry_type_name(v as i32) {
                            Ok(Value::String(name.to_string()))
                        } else {
                            Ok(Value::Number(v.into()))
                        }
                    }
                    _ => Ok(Value::Number(v.into())),
                }
            }
            "UInt32" => {
                let v = self.read_u32()?;
                Ok(Value::Number(v.into()))
            }
            "Int32" => {
                let v = self.read_u32()?;
                let signed = v as i32;
                Ok(Value::Number(signed.into()))
            }
            "UInt64" => {
                let v = self.read_u64()?;
                // MPToken amount fields render as decimal; every other UInt64 is hex.
                if definitions::is_decimal_uint64(field_name) {
                    Ok(Value::String(v.to_string()))
                } else {
                    Ok(Value::String(format!("{v:016X}")))
                }
            }
            "Hash128" => {
                let bytes = self.read_bytes(16)?;
                Ok(Value::String(hex::encode_upper(bytes)))
            }
            "Hash160" => {
                let bytes = self.read_bytes(20)?;
                Ok(Value::String(hex::encode_upper(bytes)))
            }
            "Hash192" => {
                let bytes = self.read_bytes(24)?;
                Ok(Value::String(hex::encode_upper(bytes)))
            }
            "Hash256" => {
                let bytes = self.read_bytes(32)?;
                Ok(Value::String(hex::encode_upper(bytes)))
            }
            "Amount" => self.parse_amount(),
            "Blob" => {
                let len = self.read_vl_length()?;
                let bytes = self.read_bytes(len)?;
                Ok(Value::String(hex::encode_upper(bytes)))
            }
            "AccountID" => {
                let len = self.read_vl_length()?;
                let bytes = self.read_bytes(len)?;
                // An empty VL is the SOTemplate-default (unset) account, e.g.
                // UNLModify's sfAccount. Render it as an empty string, the
                // inverse of the serializer's empty-account handling.
                if bytes.is_empty() {
                    return Ok(Value::String(String::new()));
                }
                // Encode as classic address
                let account_id = rxrpl_primitives::AccountId::from_slice(bytes)
                    .map_err(|e| CodecError::InvalidAddress(e.to_string()))?;
                let address = crate::address::encode_account_id(&account_id);
                Ok(Value::String(address))
            }
            "STObject" => self.parse_object(),
            "STArray" => self.parse_array(),
            "Vector256" => {
                let len = self.read_vl_length()?;
                let count = len / 32;
                let mut arr = Vec::with_capacity(count);
                for _ in 0..count {
                    let bytes = self.read_bytes(32)?;
                    arr.push(Value::String(hex::encode_upper(bytes)));
                }
                Ok(Value::Array(arr))
            }
            "PathSet" => self.parse_pathset(),
            "Issue" => self.parse_issue(),
            "Currency" => {
                let bytes = self.read_bytes(20)?;
                Ok(Value::String(decode_currency_code(bytes)))
            }
            "XChainBridge" => self.parse_xchain_bridge(),
            "Number" => self.parse_number(),
            "UInt96" => {
                let bytes = self.read_bytes(12)?;
                Ok(Value::String(hex::encode_upper(bytes)))
            }
            "UInt160" => {
                let bytes = self.read_bytes(20)?;
                Ok(Value::String(hex::encode_upper(bytes)))
            }
            "UInt192" => {
                let bytes = self.read_bytes(24)?;
                Ok(Value::String(hex::encode_upper(bytes)))
            }
            "UInt224" => {
                let bytes = self.read_bytes(28)?;
                Ok(Value::String(hex::encode_upper(bytes)))
            }
            "UInt256" => {
                let bytes = self.read_bytes(32)?;
                Ok(Value::String(hex::encode_upper(bytes)))
            }
            "UInt384" => {
                let bytes = self.read_bytes(48)?;
                Ok(Value::String(hex::encode_upper(bytes)))
            }
            "UInt512" => {
                let bytes = self.read_bytes(64)?;
                Ok(Value::String(hex::encode_upper(bytes)))
            }
            other => Err(CodecError::UnsupportedType(format!(
                "unsupported field type: {other}"
            ))),
        }
    }

    fn parse_amount(&mut self) -> Result<Value, CodecError> {
        let raw = self.read_u64()?;

        // MPT amounts begin with a separate marker byte (0x20 or 0x60),
        // followed by the full eight-byte magnitude and 24-byte issuance ID.
        if raw & 0x8000_0000_0000_0000 == 0 {
            if raw & 0x2000_0000_0000_0000 != 0 {
                let marker = (raw >> 56) as u8;
                if marker != 0x20 && marker != 0x60 {
                    return Err(CodecError::UnsupportedType(format!(
                        "invalid MPT amount marker: {marker:#04x}"
                    )));
                }
                let magnitude = ((raw & 0x00FF_FFFF_FFFF_FFFF) << 8) | self.read_u8()? as u64;
                if magnitude > i64::MAX as u64 || (magnitude == 0 && marker == 0x20) {
                    return Err(CodecError::UnsupportedType(
                        "non-canonical MPT amount magnitude".to_string(),
                    ));
                }
                let id = self.read_bytes(24)?;
                let value = if marker == 0x20 {
                    format!("-{magnitude}")
                } else {
                    magnitude.to_string()
                };
                let mut map = Map::new();
                map.insert("value".to_string(), Value::String(value));
                map.insert(
                    "mpt_issuance_id".to_string(),
                    Value::String(hex::encode_upper(id)),
                );
                return Ok(Value::Object(map));
            }
            // XRP amount
            let positive = raw & 0x4000_0000_0000_0000 != 0;
            let amount = raw & 0x3FFF_FFFF_FFFF_FFFF;
            let drops = if positive {
                amount as i64
            } else {
                -(amount as i64)
            };
            Ok(Value::String(drops.to_string()))
        } else {
            // IOU amount
            let value_str = decode_iou_value(raw)?;

            // Read currency (20 bytes) and issuer (20 bytes)
            let currency_bytes = self.read_bytes(20)?;
            let issuer_bytes = self.read_bytes(20)?;

            let currency = decode_currency_code(currency_bytes);
            let issuer = {
                let account_id = rxrpl_primitives::AccountId::from_slice(issuer_bytes)
                    .map_err(|e| CodecError::InvalidAddress(e.to_string()))?;
                crate::address::encode_account_id(&account_id)
            };

            let mut map = Map::new();
            map.insert("value".to_string(), Value::String(value_str));
            map.insert("currency".to_string(), Value::String(currency));
            map.insert("issuer".to_string(), Value::String(issuer));
            Ok(Value::Object(map))
        }
    }

    fn parse_array(&mut self) -> Result<Value, CodecError> {
        let mut arr = Vec::new();

        while self.remaining() > 0 {
            let (type_code, field_code, consumed) =
                field_id::decode_field_id(&self.data[self.pos..])?;
            self.pos += consumed;

            // Array end marker
            if type_code == 15 && field_code == 1 {
                break;
            }

            let Some(def) = definitions::get_field_by_header(type_code, field_code) else {
                // Skip unknown array wrapper element
                self.skip_field(14)?; // array elements are STObject wrappers
                continue;
            };

            let inner = self.parse_object()?;
            let mut wrapper = Map::new();
            wrapper.insert(def.name.clone(), inner);
            arr.push(Value::Object(wrapper));
        }

        Ok(Value::Array(arr))
    }

    fn parse_pathset(&mut self) -> Result<Value, CodecError> {
        let mut paths = Vec::new();
        let mut current_path = Vec::new();

        loop {
            if self.remaining() == 0 {
                break;
            }

            let type_byte = self.read_u8()?;

            if type_byte == 0x00 {
                // End of PathSet
                if !current_path.is_empty() {
                    paths.push(Value::Array(std::mem::take(&mut current_path)));
                }
                break;
            } else if type_byte == 0xFF {
                // Path separator. Skip empty paths: rippled never emits a
                // path with zero steps, and pushing one here would not
                // survive a re-encode (encode collapses it away).
                if !current_path.is_empty() {
                    paths.push(Value::Array(std::mem::take(&mut current_path)));
                }
            } else {
                // Path step. Valid type bytes only set account (0x01),
                // currency (0x10) and/or issuer (0x20) bits. Any other bit
                // makes the step non-canonical: an unrecognized bit (or none
                // at all) would be dropped on re-encode, breaking round-trip.
                const PATH_STEP_TYPE_MASK: u8 = 0x01 | 0x10 | 0x20;
                if type_byte & !PATH_STEP_TYPE_MASK != 0 {
                    return Err(CodecError::UnsupportedType(format!(
                        "non-canonical path step type byte: {type_byte:#04x}"
                    )));
                }

                let mut step = Map::new();

                if type_byte & 0x01 != 0 {
                    let bytes = self.read_bytes(20)?;
                    let account_id = rxrpl_primitives::AccountId::from_slice(bytes)
                        .map_err(|e| CodecError::InvalidAddress(e.to_string()))?;
                    let address = crate::address::encode_account_id(&account_id);
                    step.insert("account".to_string(), Value::String(address));
                }
                if type_byte & 0x10 != 0 {
                    let bytes = self.read_bytes(20)?;
                    step.insert(
                        "currency".to_string(),
                        Value::String(decode_currency_code(bytes)),
                    );
                }
                if type_byte & 0x20 != 0 {
                    let bytes = self.read_bytes(20)?;
                    let account_id = rxrpl_primitives::AccountId::from_slice(bytes)
                        .map_err(|e| CodecError::InvalidAddress(e.to_string()))?;
                    let address = crate::address::encode_account_id(&account_id);
                    step.insert("issuer".to_string(), Value::String(address));
                }

                current_path.push(Value::Object(step));
            }
        }

        Ok(Value::Array(paths))
    }

    pub(crate) fn parse_number(&mut self) -> Result<Value, CodecError> {
        // STNumber: int64 mantissa || int32 exponent (rippled large-mantissa).
        let mantissa = i64::from_be_bytes(self.read_bytes(8)?.try_into().unwrap());
        let exponent = i32::from_be_bytes(self.read_bytes(4)?.try_into().unwrap());
        if mantissa == 0 {
            return Ok(Value::String("0".to_string()));
        }
        let n = rxrpl_amount::number::Number::new(mantissa < 0, mantissa.unsigned_abs(), exponent);
        Ok(Value::String(n.to_decimal_string()))
    }

    /// XChainBridge: door(VL AccountID) + issue, twice (rippled STXChainBridge::add).
    fn parse_xchain_bridge(&mut self) -> Result<Value, CodecError> {
        let mut map = Map::new();
        for (door, issue) in [
            ("LockingChainDoor", "LockingChainIssue"),
            ("IssuingChainDoor", "IssuingChainIssue"),
        ] {
            let len = self.read_vl_length()?;
            let bytes = self.read_bytes(len)?;
            let account_id = rxrpl_primitives::AccountId::from_slice(bytes)
                .map_err(|e| CodecError::InvalidAddress(e.to_string()))?;
            map.insert(
                door.to_string(),
                Value::String(crate::address::encode_account_id(&account_id)),
            );
            map.insert(issue.to_string(), self.parse_issue()?);
        }
        Ok(Value::Object(map))
    }

    fn read_issue(&mut self) -> Result<WireIssue<'a>, CodecError> {
        let first = self.read_bytes(20)?;
        if first == [0; 20] {
            return Ok(WireIssue::Xrp);
        }
        let second = self.read_bytes(20)?;
        if second == super::MPT_ISSUE_MARKER {
            Ok(WireIssue::Mpt {
                issuer: first,
                sequence: self.read_u32()?,
            })
        } else {
            Ok(WireIssue::Iou {
                currency: first,
                issuer: second,
            })
        }
    }

    fn parse_issue(&mut self) -> Result<Value, CodecError> {
        match self.read_issue()? {
            WireIssue::Xrp => Ok(serde_json::json!({"currency": "XRP"})),
            WireIssue::Iou { currency, issuer } => {
                let account = rxrpl_primitives::AccountId::from_slice(issuer)
                    .map_err(|e| CodecError::InvalidAddress(e.to_string()))?;
                Ok(serde_json::json!({
                    "currency": decode_currency_code(currency),
                    "issuer": crate::address::encode_account_id(&account)
                }))
            }
            WireIssue::Mpt { issuer, sequence } => {
                let mut id = [0; 24];
                id[..4].copy_from_slice(&sequence.to_le_bytes());
                id[4..].copy_from_slice(issuer);
                Ok(serde_json::json!({"mpt_issuance_id": hex::encode_upper(id)}))
            }
        }
    }
}

fn decode_currency_code(bytes: &[u8]) -> String {
    if bytes.len() != 20 {
        return hex::encode_upper(bytes);
    }

    // Check if standard: bytes 0-11 and 15-19 are zero, 12-14 are ASCII
    let is_standard = bytes[..12].iter().all(|&b| b == 0)
        && bytes[15..].iter().all(|&b| b == 0)
        && bytes[12..15].iter().all(|&b| b.is_ascii_graphic());

    if is_standard && bytes[12..15] != [0, 0, 0] {
        String::from_utf8_lossy(&bytes[12..15]).to_string()
    } else if bytes.iter().all(|&b| b == 0) {
        "XRP".to_string()
    } else {
        hex::encode_upper(bytes)
    }
}

fn decode_iou_value(raw: u64) -> Result<String, CodecError> {
    // bit 63: not XRP (always 1)
    // bit 62: positive (1) or negative (0)
    // bits 54-61: exponent + 97
    // bits 0-53: mantissa
    let positive = raw & 0x4000_0000_0000_0000 != 0;
    let exponent = ((raw >> 54) & 0xFF) as i32 - 97;
    let mantissa = raw & 0x003F_FFFF_FFFF_FFFF;

    if mantissa == 0 {
        return Ok("0".to_string());
    }

    // A non-zero IOU amount is canonical only when the mantissa is normalized
    // to 16 significant digits and the exponent is in [-96, 80] (rippled
    // STAmount cMinValue/cMaxValue/cMinOffset/cMaxOffset). A non-canonical
    // encoding cannot survive a re-encode round-trip; reject it like rippled.
    const MIN_MANTISSA: u64 = 1_000_000_000_000_000;
    const MAX_MANTISSA: u64 = 9_999_999_999_999_999;
    const MIN_EXPONENT: i32 = -96;
    const MAX_EXPONENT: i32 = 80;
    if !(MIN_MANTISSA..=MAX_MANTISSA).contains(&mantissa)
        || !(MIN_EXPONENT..=MAX_EXPONENT).contains(&exponent)
    {
        return Err(CodecError::UnsupportedType(format!(
            "non-canonical IOU amount: mantissa={mantissa} exponent={exponent}"
        )));
    }

    let sign = if positive { "" } else { "-" };

    // Convert mantissa and exponent to decimal string. Strip trailing zeros
    // after the decimal point and a dangling `.` so the canonical form
    // matches rippled's STAmount text output (e.g. "50" not "50.000000000000000").
    let raw_str = if exponent == 0 {
        format!("{sign}{mantissa}")
    } else if exponent > 0 {
        let mut s = mantissa.to_string();
        for _ in 0..exponent {
            s.push('0');
        }
        format!("{sign}{s}")
    } else {
        let s = mantissa.to_string();
        let decimal_pos = s.len() as i32 + exponent;
        if decimal_pos <= 0 {
            let zeros = (-decimal_pos) as usize;
            format!("{sign}0.{}{s}", "0".repeat(zeros))
        } else {
            let pos = decimal_pos as usize;
            let (integer, decimal) = s.split_at(pos);
            if decimal.is_empty() {
                format!("{sign}{integer}")
            } else {
                format!("{sign}{integer}.{decimal}")
            }
        }
    };
    let result = if raw_str.contains('.') {
        let trimmed = raw_str.trim_end_matches('0');
        let trimmed = trimmed.trim_end_matches('.');
        trimmed.to_string()
    } else {
        raw_str
    };
    Ok(result)
}
