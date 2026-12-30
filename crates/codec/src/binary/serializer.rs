use serde_json::Value;

use super::definitions::{self, FieldDef};
use super::field;
use super::field_id;
use crate::error::CodecError;

/// Binary serializer for XRPL objects.
pub struct BinarySerializer {
    buf: Vec<u8>,
}

impl Default for BinarySerializer {
    fn default() -> Self {
        Self::new()
    }
}

impl BinarySerializer {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    pub fn write_bytes(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    fn write_u8(&mut self, val: u8) {
        self.buf.push(val);
    }

    fn write_u16(&mut self, val: u16) {
        self.buf.extend_from_slice(&val.to_be_bytes());
    }

    fn write_u32(&mut self, val: u32) {
        self.buf.extend_from_slice(&val.to_be_bytes());
    }

    fn write_u64(&mut self, val: u64) {
        self.buf.extend_from_slice(&val.to_be_bytes());
    }

    /// Write a variable-length prefix (VL encoding).
    fn write_vl_length(&mut self, len: usize) {
        if len <= 192 {
            self.write_u8(len as u8);
        } else if len <= 12480 {
            let adjusted = len - 193;
            self.write_u8((adjusted >> 8) as u8 + 193);
            self.write_u8((adjusted & 0xFF) as u8);
        } else if len <= 918744 {
            let adjusted = len - 12481;
            self.write_u8(241 + (adjusted >> 16) as u8);
            self.write_u8(((adjusted >> 8) & 0xFF) as u8);
            self.write_u8((adjusted & 0xFF) as u8);
        }
    }

    /// Serialize a JSON object in canonical field order.
    pub fn serialize_object(&mut self, json: &Value, include_all: bool) -> Result<(), CodecError> {
        let obj = json
            .as_object()
            .ok_or_else(|| CodecError::UnsupportedType("expected JSON object".to_string()))?;

        // Collect field names and sort canonically
        let mut field_names: Vec<String> = obj.keys().cloned().collect();
        field::sort_fields_canonical(&mut field_names);

        for name in &field_names {
            let Some(def) = definitions::get_field(name) else {
                continue; // Skip unknown fields
            };
            if !field::should_serialize(def, include_all) {
                continue;
            }
            let value = &obj[name];
            self.serialize_field(def, value)?;
        }

        Ok(())
    }

    fn serialize_field(&mut self, def: &FieldDef, value: &Value) -> Result<(), CodecError> {
        // Write field ID
        let id_bytes = field_id::encode_field_id(def.type_code, def.nth);
        self.write_bytes(&id_bytes);

        // Serialize the value based on the field type
        match def.field_type.as_str() {
            "UInt8" => self.serialize_uint8(value)?,
            "UInt16" => self.serialize_uint16(value, def)?,
            "UInt32" => self.serialize_uint32(value, def)?,
            "Int32" => self.serialize_int32(value)?,
            "UInt64" => self.serialize_uint64(value, def)?,
            "Hash128" => self.serialize_hash(value, 16)?,
            "Hash160" => self.serialize_hash(value, 20)?,
            "Hash192" => self.serialize_hash(value, 24)?,
            "Hash256" => self.serialize_hash(value, 32)?,
            "Amount" => self.serialize_amount(value)?,
            "Blob" => self.serialize_blob(value)?,
            "AccountID" => self.serialize_account_id(value)?,
            "STObject" => {
                self.serialize_object(value, true)?;
                // Object end marker: type=14(STObject), field=1(ObjectEndMarker)
                let end = field_id::encode_field_id(14, 1);
                self.write_bytes(&end);
            }
            "STArray" => {
                self.serialize_array(value)?;
                // Array end marker: type=15(STArray), field=1(ArrayEndMarker)
                let end = field_id::encode_field_id(15, 1);
                self.write_bytes(&end);
            }
            "Vector256" => self.serialize_vector256(value)?,
            "PathSet" => self.serialize_pathset(value)?,
            "Issue" => self.serialize_issue(value)?,
            "Currency" => self.serialize_currency(value)?,
            "XChainBridge" => self.serialize_xchain_bridge(value)?,
            "Number" => self.serialize_number(value)?,
            other => {
                return Err(CodecError::UnsupportedType(format!(
                    "unsupported field type: {other}"
                )));
            }
        }

        Ok(())
    }

    fn serialize_uint8(&mut self, value: &Value) -> Result<(), CodecError> {
        let v = value
            .as_u64()
            .ok_or_else(|| CodecError::UnsupportedType("expected u8 integer".to_string()))?;
        self.write_u8(v as u8);
        Ok(())
    }

    fn serialize_uint16(&mut self, value: &Value, def: &FieldDef) -> Result<(), CodecError> {
        // TransactionType and LedgerEntryType can be string names
        let v = if let Some(s) = value.as_str() {
            match def.name.as_str() {
                "TransactionType" => definitions::get_transaction_type_code(s)
                    .ok_or_else(|| CodecError::UnknownField(s.to_string()))?
                    as u16,
                "LedgerEntryType" => definitions::get_ledger_entry_type_code(s)
                    .ok_or_else(|| CodecError::UnknownField(s.to_string()))?
                    as u16,
                _ => return Err(CodecError::UnsupportedType("expected u16".to_string())),
            }
        } else {
            value
                .as_u64()
                .ok_or_else(|| CodecError::UnsupportedType("expected u16 integer".to_string()))?
                as u16
        };
        self.write_u16(v);
        Ok(())
    }

    fn serialize_uint32(&mut self, value: &Value, def: &FieldDef) -> Result<(), CodecError> {
        // PermissionValue accepts a string transaction-type or granular permission name,
        // mirroring rippled's STParsedJSON handling.
        if let Some(s) = value.as_str() {
            if def.name == "PermissionValue" {
                let v = definitions::resolve_permission_value(s)
                    .ok_or_else(|| CodecError::UnknownField(s.to_string()))?;
                self.write_u32(v);
                return Ok(());
            }
            // Allow numeric strings as a convenience for other UInt32 fields.
            let v: u32 = s
                .parse()
                .map_err(|_| CodecError::UnsupportedType("expected u32 integer".to_string()))?;
            self.write_u32(v);
            return Ok(());
        }
        let v = value
            .as_u64()
            .ok_or_else(|| CodecError::UnsupportedType("expected u32 integer".to_string()))?;
        self.write_u32(v as u32);
        Ok(())
    }

    fn serialize_int32(&mut self, value: &Value) -> Result<(), CodecError> {
        let v = value
            .as_i64()
            .ok_or_else(|| CodecError::UnsupportedType("expected i32 integer".to_string()))?;
        self.write_u32(v as i32 as u32);
        Ok(())
    }

    fn serialize_uint64(&mut self, value: &Value, def: &FieldDef) -> Result<(), CodecError> {
        // UInt64 in XRPL JSON is a hex string, except the MPToken amount fields
        // which rippled renders and parses as decimal.
        let radix = if definitions::is_decimal_uint64(&def.name) {
            10
        } else {
            16
        };
        let v = if let Some(s) = value.as_str() {
            u64::from_str_radix(s, radix)
                .map_err(|_| CodecError::UnsupportedType("invalid u64 string".to_string()))?
        } else {
            value
                .as_u64()
                .ok_or_else(|| CodecError::UnsupportedType("expected u64".to_string()))?
        };
        self.write_u64(v);
        Ok(())
    }

    fn serialize_hash(&mut self, value: &Value, len: usize) -> Result<(), CodecError> {
        let hex_str = value.as_str().ok_or_else(|| {
            CodecError::UnsupportedType("expected hex string for hash".to_string())
        })?;
        let bytes = hex::decode(hex_str).map_err(|e| CodecError::Hex(e.to_string()))?;
        if bytes.len() != len {
            return Err(CodecError::InvalidLength {
                expected: len,
                got: bytes.len(),
            });
        }
        self.write_bytes(&bytes);
        Ok(())
    }

    fn serialize_amount(&mut self, value: &Value) -> Result<(), CodecError> {
        if let Some(s) = value.as_str() {
            // XRP amount (drops as string)
            let drops: i64 = s
                .parse()
                .map_err(|_| CodecError::UnsupportedType("invalid XRP drops amount".to_string()))?;
            // XRP amounts: positive bit set (bit 62), then the amount
            let serialized = if drops >= 0 {
                (drops as u64) | 0x4000_0000_0000_0000
            } else {
                ((-drops) as u64) & !0x4000_0000_0000_0000
            };
            self.write_u64(serialized);
        } else if let Some(obj) = value.as_object() {
            if let Some(id) = obj.get("mpt_issuance_id") {
                let id = parse_mpt_issuance_id(id)?;
                let value_str = obj.get("value").and_then(Value::as_str).ok_or_else(|| {
                    CodecError::UnsupportedType("MPT amount missing value".to_string())
                })?;
                let negative = value_str.starts_with('-');
                let magnitude: u64 = value_str.trim_start_matches('-').parse().map_err(|_| {
                    CodecError::UnsupportedType("invalid MPT amount value".to_string())
                })?;
                if magnitude > i64::MAX as u64 || (negative && magnitude == 0) {
                    return Err(CodecError::UnsupportedType(
                        "MPT amount magnitude out of range".to_string(),
                    ));
                }
                self.write_u8(if negative { 0x20 } else { 0x60 });
                self.write_u64(magnitude);
                self.write_bytes(&id);
                return Ok(());
            }
            // IOU amount
            let value_str = obj.get("value").and_then(|v| v.as_str()).ok_or_else(|| {
                CodecError::UnsupportedType("IOU amount missing value".to_string())
            })?;
            let currency_str = obj
                .get("currency")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    CodecError::UnsupportedType("IOU amount missing currency".to_string())
                })?;
            let issuer_str = obj.get("issuer").and_then(|v| v.as_str()).ok_or_else(|| {
                CodecError::UnsupportedType("IOU amount missing issuer".to_string())
            })?;

            // Serialize IOU amount (8 bytes) + currency (20 bytes) + issuer (20 bytes) = 48 bytes
            self.serialize_iou_value(value_str)?;
            self.serialize_currency_code(currency_str)?;
            self.serialize_account_id_raw(issuer_str)?;
        } else {
            return Err(CodecError::UnsupportedType(
                "amount must be string or object".to_string(),
            ));
        }
        Ok(())
    }

    fn serialize_iou_value(&mut self, value_str: &str) -> Result<(), CodecError> {
        if value_str == "0" || value_str == "0.0" {
            // Zero IOU amount: special encoding
            self.write_u64(0x8000_0000_0000_0000);
            return Ok(());
        }

        let negative = value_str.starts_with('-');
        let abs_str = if negative { &value_str[1..] } else { value_str };

        // Parse into mantissa and exponent
        let (mantissa, exponent) = parse_decimal(abs_str)?;

        // XRPL IOU amounts have a canonical exponent range of [-96, 80]
        // (rippled STAmount cMinOffset/cMaxOffset). A value outside it is
        // not a representable IOU amount; refuse it rather than wrapping
        // `exponent + 97` past 8 bits into a garbage encoding.
        const MIN_IOU_EXPONENT: i32 = -96;
        const MAX_IOU_EXPONENT: i32 = 80;
        if mantissa != 0 && !(MIN_IOU_EXPONENT..=MAX_IOU_EXPONENT).contains(&exponent) {
            return Err(CodecError::UnsupportedType(format!(
                "IOU amount exponent {exponent} out of range [{MIN_IOU_EXPONENT}, {MAX_IOU_EXPONENT}]"
            )));
        }

        // XRPL IOU encoding:
        // bit 63: not XRP (always 1 for IOU)
        // bit 62: positive (1) or negative (0)
        // bits 54-61: exponent + 97 (8 bits)
        // bits 0-53: mantissa (54 bits)
        let sign_bit: u64 = if negative { 0 } else { 1 << 62 };
        let exp_bits = ((exponent + 97) as u64 & 0xFF) << 54;
        let mantissa_bits = mantissa & 0x003F_FFFF_FFFF_FFFF;

        let serialized = 0x8000_0000_0000_0000 | sign_bit | exp_bits | mantissa_bits;
        self.write_u64(serialized);
        Ok(())
    }

    fn serialize_currency_code(&mut self, currency: &str) -> Result<(), CodecError> {
        if currency == "XRP" {
            // XRP's currency code is 20 zero bytes, not the ASCII "XRP" — the
            // parser decodes all-zero codes back to "XRP", so the encoder must
            // mirror it (e.g. an Oracle PriceData BaseAsset of XRP).
            self.write_bytes(&[0u8; 20]);
        } else if currency.len() == 3 {
            // Standard 3-char currency code
            let mut bytes = [0u8; 20];
            bytes[12] = currency.as_bytes()[0];
            bytes[13] = currency.as_bytes()[1];
            bytes[14] = currency.as_bytes()[2];
            self.write_bytes(&bytes);
        } else if currency.len() == 40 {
            // Non-standard 20-byte hex currency
            let bytes = hex::decode(currency).map_err(|e| CodecError::Hex(e.to_string()))?;
            self.write_bytes(&bytes);
        } else {
            return Err(CodecError::UnsupportedType(format!(
                "invalid currency code: {currency}"
            )));
        }
        Ok(())
    }

    fn serialize_account_id_raw(&mut self, account: &str) -> Result<(), CodecError> {
        // Can be a classic address or hex
        if account.len() == 40 {
            // Hex account ID
            let bytes = hex::decode(account).map_err(|e| CodecError::Hex(e.to_string()))?;
            self.write_bytes(&bytes);
        } else {
            // Classic address -- decode it
            let account_id = crate::address::decode_account_id(account)?;
            self.write_bytes(account_id.as_bytes());
        }
        Ok(())
    }

    fn serialize_blob(&mut self, value: &Value) -> Result<(), CodecError> {
        let hex_str = value.as_str().ok_or_else(|| {
            CodecError::UnsupportedType("expected hex string for blob".to_string())
        })?;
        let bytes = hex::decode(hex_str).map_err(|e| CodecError::Hex(e.to_string()))?;
        self.write_vl_length(bytes.len());
        self.write_bytes(&bytes);
        Ok(())
    }

    fn serialize_account_id(&mut self, value: &Value) -> Result<(), CodecError> {
        let s = value.as_str().ok_or_else(|| {
            CodecError::UnsupportedType("expected string for AccountID".to_string())
        })?;

        // An empty string denotes the SOTemplate-default (unset) account, which
        // rippled serializes as an empty VL (length 0, no bytes). This is how
        // the zero-Account UNLModify pseudo-transaction encodes sfAccount --
        // distinct from an explicit ACCOUNT_ZERO, which is 20 zero bytes.
        if s.is_empty() {
            self.write_vl_length(0);
            return Ok(());
        }

        let account_bytes = if s.len() == 40 {
            hex::decode(s).map_err(|e| CodecError::Hex(e.to_string()))?
        } else {
            let account_id = crate::address::decode_account_id(s)?;
            account_id.as_bytes().to_vec()
        };

        // AccountID is VL-encoded
        self.write_vl_length(account_bytes.len());
        self.write_bytes(&account_bytes);
        Ok(())
    }

    fn serialize_array(&mut self, value: &Value) -> Result<(), CodecError> {
        let arr = value
            .as_array()
            .ok_or_else(|| CodecError::UnsupportedType("expected JSON array".to_string()))?;

        for item in arr {
            // Each array element is a wrapper object with one key
            if let Some(obj) = item.as_object() {
                for (key, val) in obj {
                    if let Some(def) = definitions::get_field(key) {
                        let id_bytes = field_id::encode_field_id(def.type_code, def.nth);
                        self.write_bytes(&id_bytes);
                        self.serialize_object(val, true)?;
                        // Object end marker
                        let end = field_id::encode_field_id(14, 1);
                        self.write_bytes(&end);
                    }
                }
            }
        }

        Ok(())
    }

    fn serialize_vector256(&mut self, value: &Value) -> Result<(), CodecError> {
        let arr = value.as_array().ok_or_else(|| {
            CodecError::UnsupportedType("expected array for Vector256".to_string())
        })?;

        let total_len = arr.len() * 32;
        self.write_vl_length(total_len);

        for item in arr {
            let hex_str = item.as_str().ok_or_else(|| {
                CodecError::UnsupportedType("expected hex string in Vector256".to_string())
            })?;
            let bytes = hex::decode(hex_str).map_err(|e| CodecError::Hex(e.to_string()))?;
            if bytes.len() != 32 {
                return Err(CodecError::InvalidLength {
                    expected: 32,
                    got: bytes.len(),
                });
            }
            self.write_bytes(&bytes);
        }

        Ok(())
    }

    fn serialize_pathset(&mut self, value: &Value) -> Result<(), CodecError> {
        let paths = value
            .as_array()
            .ok_or_else(|| CodecError::UnsupportedType("expected array for PathSet".to_string()))?;

        for (i, path) in paths.iter().enumerate() {
            let steps = path.as_array().ok_or_else(|| {
                CodecError::UnsupportedType("expected array for path".to_string())
            })?;

            for step in steps {
                let obj = step.as_object().ok_or_else(|| {
                    CodecError::UnsupportedType("expected object for path step".to_string())
                })?;

                let mut type_byte: u8 = 0;
                if obj.contains_key("account") {
                    type_byte |= 0x01;
                }
                if obj.contains_key("currency") {
                    type_byte |= 0x10;
                }
                if obj.contains_key("issuer") {
                    type_byte |= 0x20;
                }

                self.write_u8(type_byte);

                if let Some(account) = obj.get("account").and_then(|v| v.as_str()) {
                    self.serialize_account_id_raw(account)?;
                }
                if let Some(currency) = obj.get("currency").and_then(|v| v.as_str()) {
                    self.serialize_currency_code(currency)?;
                }
                if let Some(issuer) = obj.get("issuer").and_then(|v| v.as_str()) {
                    self.serialize_account_id_raw(issuer)?;
                }
            }

            if i < paths.len() - 1 {
                self.write_u8(0xFF); // Path separator
            }
        }
        self.write_u8(0x00); // PathSet end
        Ok(())
    }

    /// XChainBridge serializes inline as door(VL AccountID) + issue, twice, with
    /// no field IDs or end marker (rippled STXChainBridge::add).
    fn serialize_xchain_bridge(&mut self, value: &Value) -> Result<(), CodecError> {
        let o = value.as_object().ok_or_else(|| {
            CodecError::UnsupportedType("expected object for XChainBridge".to_string())
        })?;
        for (door, issue) in [
            ("LockingChainDoor", "LockingChainIssue"),
            ("IssuingChainDoor", "IssuingChainIssue"),
        ] {
            let d = o.get(door).ok_or_else(|| {
                CodecError::UnsupportedType(format!("XChainBridge missing {door}"))
            })?;
            self.serialize_account_id(d)?;
            let i = o.get(issue).ok_or_else(|| {
                CodecError::UnsupportedType(format!("XChainBridge missing {issue}"))
            })?;
            self.serialize_issue(i)?;
        }
        Ok(())
    }

    fn serialize_issue(&mut self, value: &Value) -> Result<(), CodecError> {
        let obj = value
            .as_object()
            .ok_or_else(|| CodecError::UnsupportedType("expected object for Issue".to_string()))?;

        if let Some(id) = obj.get("mpt_issuance_id") {
            if obj.contains_key("currency") || obj.contains_key("issuer") {
                return Err(CodecError::UnsupportedType(
                    "MPT Issue cannot include currency or issuer".to_string(),
                ));
            }
            let id = parse_mpt_issuance_id(id)?;
            let issuer = &id[4..];
            if issuer == [0; 20] {
                return Err(CodecError::InvalidAddress(
                    "MPT issuer would encode as XRP".to_string(),
                ));
            }
            // xrpld 2.6.2 STIssue::add loads the ID prefix as a little-endian
            // integer before writing it in network order after noAccount().
            self.write_bytes(issuer);
            self.write_bytes(&super::MPT_ISSUE_MARKER);
            self.write_u32(u32::from_le_bytes(id[..4].try_into().unwrap()));
            return Ok(());
        }

        let currency = obj
            .get("currency")
            .and_then(|v| v.as_str())
            .ok_or_else(|| CodecError::UnsupportedType("Issue missing currency".to_string()))?;

        self.serialize_currency_code(currency)?;

        if currency != "XRP" {
            if let Some(issuer) = obj.get("issuer").and_then(|v| v.as_str()) {
                self.serialize_account_id_raw(issuer)?;
            }
        }

        Ok(())
    }

    fn serialize_number(&mut self, value: &Value) -> Result<(), CodecError> {
        // STNumber is `int64 mantissa || int32 exponent` (12 bytes), using
        // rippled's large-mantissa Number normalization. Zero is all-zero.
        let value_str = value
            .as_str()
            .ok_or_else(|| CodecError::UnsupportedType("expected string for Number".to_string()))?;
        let iou = rxrpl_amount::iou::IOUAmount::from_decimal_string(value_str)
            .map_err(|_| CodecError::UnsupportedType("invalid Number value".to_string()))?;
        let (mantissa, exponent) = if iou.is_zero() {
            (0i64, 0i32)
        } else {
            let n = rxrpl_amount::number::Number::from_iou(&iou);
            let m = n.mantissa() as i64;
            (if n.negative() { -m } else { m }, n.exponent())
        };
        self.write_bytes(&mantissa.to_be_bytes());
        self.write_bytes(&exponent.to_be_bytes());
        Ok(())
    }

    fn serialize_currency(&mut self, value: &Value) -> Result<(), CodecError> {
        let s = value.as_str().ok_or_else(|| {
            CodecError::UnsupportedType("expected string for Currency".to_string())
        })?;
        self.serialize_currency_code(s)
    }
}

fn parse_mpt_issuance_id(value: &Value) -> Result<[u8; 24], CodecError> {
    let id = value.as_str().ok_or_else(|| {
        CodecError::UnsupportedType("MPT issuance ID must be a hex string".to_string())
    })?;
    let bytes = hex::decode(id).map_err(|e| CodecError::Hex(e.to_string()))?;
    bytes
        .try_into()
        .map_err(|bytes: Vec<u8>| CodecError::InvalidLength {
            expected: 24,
            got: bytes.len(),
        })
}

/// Parse a decimal string into (mantissa, exponent) where value = mantissa * 10^exponent.
/// The mantissa is normalized to 16 significant digits (`[10^15, 10^16)`).
///
/// Handled forms, all yielding the SAME canonical pair for equal values:
///   - plain integer / fixed-point: `"100"`, `"100.50"`, `"0.000001"`
///   - scientific notation:        `"9999999999999999e79"`, `"1e-10"`
///   - fully-expanded large ints:  `"9999999999999999" + 79 zeros`
///
/// The parse is purely string-based (no `f64`), so it is exact and never
/// overflows on long inputs. This matters because our IOU binary decoder emits
/// large positive-exponent values in expanded form while rippled's metadata
/// emits the equivalent value in scientific form (`STAmount::getText`); both must
/// re-encode to byte-identical wire bytes.
fn parse_decimal(s: &str) -> Result<(u64, i32), CodecError> {
    let bad = || CodecError::UnsupportedType(format!("invalid decimal: {s}"));

    // Split off a scientific exponent suffix, if any.
    let (num, sci_exp): (&str, i32) = match s.find(['e', 'E']) {
        Some(pos) => (&s[..pos], s[pos + 1..].parse::<i32>().map_err(|_| bad())?),
        None => (s, 0),
    };

    // Split the integer and fractional parts.
    let mut parts = num.splitn(2, '.');
    let integer_part = parts.next().unwrap_or("");
    let decimal_part = parts.next().unwrap_or("");
    if num.matches('.').count() > 1 {
        return Err(bad());
    }
    if !integer_part.bytes().all(|b| b.is_ascii_digit())
        || !decimal_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(bad());
    }

    // value = digits * 10^(sci_exp - decimal_len)
    let mut digits = format!("{integer_part}{decimal_part}");
    let mut e = sci_exp - decimal_part.len() as i32;

    // Drop leading zeros (do not change the value).
    let lead = digits.len() - digits.trim_start_matches('0').len();
    digits.drain(..lead);
    if digits.is_empty() {
        return Ok((0, 0)); // value is zero
    }

    // Move trailing zeros into the exponent so the mantissa stays short and the
    // u64 parse below never overflows on an expanded large integer.
    while digits.len() > 1 && digits.ends_with('0') {
        digits.pop();
        e += 1;
    }

    // Keep at most 16 significant digits (rippled's canonicalize divides toward
    // zero when the value exceeds the max mantissa); bump the exponent for any
    // dropped low-order digits.
    const SIG_DIGITS: usize = 16;
    if digits.len() > SIG_DIGITS {
        e += (digits.len() - SIG_DIGITS) as i32;
        digits.truncate(SIG_DIGITS);
    }

    let mut m: u64 = digits
        .parse()
        .map_err(|_| CodecError::UnsupportedType(format!("invalid mantissa: {digits}")))?;

    // Normalize the mantissa into [10^15, 10^16).
    while m < 1_000_000_000_000_000 {
        m *= 10;
        e -= 1;
    }
    while m >= 10_000_000_000_000_000 {
        m /= 10;
        e += 1;
    }

    Ok((m, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_decimal_integer() {
        let (m, e) = parse_decimal("100").unwrap();
        // 100 normalized: mantissa=1_000_000_000_000_000, exponent=-13
        assert!(m >= 1_000_000_000_000_000);
        assert!(m < 10_000_000_000_000_000);
        // Verify: m * 10^e == 100
        assert_eq!(e, -13);
        assert_eq!(m, 1_000_000_000_000_000);
    }

    #[test]
    fn unl_modify_empty_account_is_byte_exact_and_round_trips() {
        // rippled leaves sfAccount at the SOTemplate default on UNLModify, so it
        // serializes as an EMPTY VL (`8100`), not 20 zero bytes. An empty
        // Account string must drive that path, match rippled byte-for-byte, and
        // decode back to "". Oracle: hash-verified mainnet UNLModify
        // 32ECFA4C... at ledger 105298944 (Disabling=0).
        let tx = serde_json::json!({
            "TransactionType": "UNLModify",
            "Account": "",
            "Sequence": 0u32,
            "Fee": "0",
            "SigningPubKey": "",
            "LedgerSequence": 105298944u32,
            "UNLModifyDisabling": 0u32,
            "UNLModifyValidator": "EDD3DB9E85A9B26772464BE9FCE120007E504AAF7AFF4648FA24E155B35A48FE6D",
        });
        let bytes = crate::binary::encode(&tx).unwrap();
        let oracle = "1200662400000000260646bc006840000000000000007300701321edd3db9e85a9b26772464be9fce120007e504aaf7aff4648fa24e155b35a48fe6d810000101100";
        assert_eq!(
            hex::encode(&bytes),
            oracle,
            "UNLModify must serialize byte-for-byte like rippled"
        );
        let back = crate::binary::decode(&bytes).unwrap();
        assert_eq!(back["Account"], "", "empty VL Account must decode to \"\"");
    }

    #[test]
    fn parse_decimal_with_fraction() {
        let (m, _e) = parse_decimal("100.50").unwrap();
        assert!(m >= 1_000_000_000_000_000);
        assert!(m < 10_000_000_000_000_000);
    }

    #[test]
    fn parse_decimal_large_value_scientific_and_expanded_agree() {
        // A near-max IOU limit. Our binary decoder emits it fully expanded while
        // rippled's STAmount::getText emits scientific notation; both must parse
        // to the identical canonical (mantissa, exponent) so they re-encode to
        // byte-identical wire bytes. The expanded form is 95 digits and must not
        // overflow the parse.
        let scientific = "9999999999999999e79";
        let expanded = format!("9999999999999999{}", "0".repeat(79));
        let a = parse_decimal(scientific).unwrap();
        let b = parse_decimal(&expanded).unwrap();
        assert_eq!(a, b);
        assert_eq!(a, (9_999_999_999_999_999u64, 79));
    }

    #[test]
    fn parse_decimal_large_value_serializes_without_error() {
        // Regression: encoding a large IOU limit used to abort the whole tx with
        // "invalid mantissa" because the expanded integer string overflowed u64.
        for v in [
            "9999999999999999e79",
            &format!("9999999999999999{}", "0".repeat(79)),
        ] {
            let mut s = BinarySerializer::new();
            s.serialize_iou_value(v)
                .unwrap_or_else(|e| panic!("serialize {v} failed: {e:?}"));
            assert_eq!(s.into_bytes().len(), 8);
        }
    }

    #[test]
    fn parse_decimal_negative_exponent_scientific() {
        // value = 1e-10 -> mantissa 10^15, exponent -25.
        assert_eq!(
            parse_decimal("1e-10").unwrap(),
            (1_000_000_000_000_000u64, -25)
        );
        // equivalent fixed-point form must agree.
        assert_eq!(
            parse_decimal("0.0000000001").unwrap(),
            (1_000_000_000_000_000u64, -25)
        );
    }

    #[test]
    fn serialize_xrp_amount() {
        let mut s = BinarySerializer::new();
        s.serialize_amount(&Value::String("1000000".to_string()))
            .unwrap();
        let bytes = s.into_bytes();
        assert_eq!(bytes.len(), 8);
        // Should have the positive bit set
        assert!(bytes[0] & 0x40 != 0);
    }

    #[test]
    fn vault_create_mpt_issue_round_trips_signed_blob() {
        // xrpl-test 2acf16e6, rippled-2.6.2/app/Vault/MPT_shares_to_a_vault.json, step 12.
        let blob = hex::decode(concat!(
            "1200412400000005684000000002FAF080",
            "732102F8FB2BBECB8D1088BF88065A1A7E6ED0175D7EBED5AA9F72847CE8C0CB43DC91",
            "744630440220172788BD7B6518987739F787B13451046B406AED7301752022C80FC19A230832",
            "022077FDE9EF55FC93B82C810C8232AE160580F2D23F2C5D7C2805AFF9442CC586E7",
            "8114634F00EE1F96A8BBF9CE76BC172AEA81E2C1B825",
            "03185E7AE0F677CFC3478DD710CD900EE92B99AB5B7A",
            "0000000000000000000000000000000000000001",
            "04000000",
        ))
        .unwrap();
        let tx = crate::binary::decode(&blob).unwrap();
        assert_eq!(tx["TransactionType"], "VaultCreate");
        assert_eq!(
            tx["Asset"],
            serde_json::json!({"mpt_issuance_id": "000000045E7AE0F677CFC3478DD710CD900EE92B99AB5B7A"})
        );
        assert_eq!(crate::binary::encode(&tx).unwrap(), blob);
    }

    #[test]
    fn issue_wire_forms_keep_adjacent_fields_aligned() {
        use crate::binary::{decode, encode, extract_field};
        let tx = serde_json::json!({
            "LockingChainIssue": {"currency": "XRP"},
            "IssuingChainIssue": {"currency": "USD", "issuer": "r9cZ5oHbdL4Z9Maj6TdnfAos35nVzYuNds"},
            "Asset": {"mpt_issuance_id": "012345675E7AE0F677CFC3478DD710CD900EE92B99AB5B7A"},
            "Asset2": {"currency": "XRP"}
        });
        let blob = hex::decode(concat!(
            "0118",
            "0000000000000000000000000000000000000000",
            "0218",
            "0000000000000000000000005553440000000000",
            "5E7AE0F677CFC3478DD710CD900EE92B99AB5B7A",
            "0318",
            "5E7AE0F677CFC3478DD710CD900EE92B99AB5B7A",
            "0000000000000000000000000000000000000001",
            "67452301",
            "0418",
            "0000000000000000000000000000000000000000"
        ))
        .unwrap();
        assert_eq!(encode(&tx).unwrap(), blob);
        assert_eq!(decode(&blob).unwrap(), tx);
        let asset = extract_field(&blob, 24, 3).unwrap().unwrap();
        assert_eq!(asset.len(), 44);
        assert_eq!(extract_field(&blob, 24, 4).unwrap(), Some(vec![0; 20]));

        let mut unknown = vec![0, 24, 250];
        unknown.extend_from_slice(&asset);
        unknown.extend_from_slice(&[0x24, 0, 0, 0, 5]);
        assert_eq!(
            decode(&unknown).unwrap(),
            serde_json::json!({"Sequence": 5})
        );
    }

    #[test]
    fn extract_field_skips_inline_bridge_issues() {
        let value = serde_json::json!({
            "XChainBridge": {
                "LockingChainDoor": "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh",
                "LockingChainIssue": {"mpt_issuance_id": "012345675E7AE0F677CFC3478DD710CD900EE92B99AB5B7A"},
                "IssuingChainDoor": "r9cZA1mLK5R5Am25ArfXFmqgNwjZgnfk59",
                "IssuingChainIssue": {"currency": "XRP"}
            },
            "BaseAsset": "XRP"
        });
        let blob = crate::binary::encode(&value).unwrap();
        assert_eq!(crate::binary::decode(&blob).unwrap(), value);
        assert_eq!(
            crate::binary::extract_field(&blob, 26, 1).unwrap(),
            Some(vec![0; 20])
        );
    }

    #[test]
    fn mpt_issue_rejects_invalid_ids_and_truncated_fields() {
        use crate::binary::{decode, encode, extract_field};
        for id in [
            Value::Null,
            serde_json::json!(42),
            "AB".into(),
            "FF".repeat(25).into(),
            "GG".repeat(24).into(),
            "00".repeat(24).into(),
        ] {
            assert!(encode(&serde_json::json!({"Asset": {"mpt_issuance_id": id}})).is_err());
        }
        let id = "11".repeat(24);
        assert!(
            encode(&serde_json::json!({"Asset": {"mpt_issuance_id": id, "currency": "XRP"}}))
                .is_err()
        );
        let blob = encode(&serde_json::json!({"Asset": {"mpt_issuance_id": id}})).unwrap();
        for n in 2..blob.len() {
            assert!(matches!(decode(&blob[..n]), Err(CodecError::UnexpectedEnd)));
            assert!(matches!(
                extract_field(&blob[..n], 24, 3),
                Err(CodecError::UnexpectedEnd)
            ));
        }
    }

    #[test]
    fn mpt_amount_wire_form_round_trips_and_skips_unknown_field() {
        let id = format!("00000001{}", "AB".repeat(20));
        for (value, marker, magnitude) in [
            ("123456789", 0x60u8, 123456789u64),
            ("-42", 0x20, 42),
            ("0", 0x60, 0),
            ("9223372036854775807", 0x60, i64::MAX as u64),
        ] {
            let amount = serde_json::json!({"mpt_issuance_id": id, "value": value});
            let tx = serde_json::json!({"Amount": amount});
            let encoded = crate::binary::encode(&tx).unwrap();
            let mut expected = vec![0x61, marker]; // sfAmount + MPT marker
            expected.extend_from_slice(&magnitude.to_be_bytes());
            expected.extend_from_slice(&hex::decode(&id).unwrap());
            assert_eq!(encoded, expected);
            if value == "123456789" {
                assert_eq!(
                    hex::encode_upper(&encoded),
                    format!("616000000000075BCD1500000001{}", "AB".repeat(20))
                );
            }
            assert_eq!(crate::binary::decode(&encoded).unwrap(), tx);

            // Unknown Amount fields use the same length rule, including the
            // final magnitude byte and the issuance ID.
            let mut with_unknown = vec![0x60, 0xFA];
            with_unknown.extend_from_slice(&encoded[1..]);
            with_unknown.extend_from_slice(&encoded);
            assert_eq!(crate::binary::decode(&with_unknown).unwrap(), tx);
            assert_eq!(
                crate::binary::extract_field(&with_unknown, 6, 1).unwrap(),
                Some(encoded[1..].to_vec())
            );
        }
    }

    #[test]
    fn ledger_105501177_mpt_payment_round_trips_exact_blob() {
        let blob = hex::decode(concat!(
            "12000022000000002405F9CBA6201B0649D20B",
            "6160000000000000000205F9CB84F8EA2AFC8370A32E2BCDF7F0C78E81BB0DE1515E",
            "68400000000000000C",
            "73210268A3AFD961A87C9EAEDB634BD50220CA42E5787BF26CC632C367B6D2B8C33296",
            "7446304402207DFF272712849DDC90A01CF88F1A3D215F38438B1CA440BF7C72592E2E212E27",
            "02205AC8976068BA2CB37136A45136A65DCE357939A502BA6BAA8069FF2FB0040A6F",
            "8114F8EA2AFC8370A32E2BCDF7F0C78E81BB0DE1515E",
            "8314CDF98EA56565DD5B2000B78788C168044F3A9708",
        ))
        .unwrap();
        let decoded = crate::binary::decode(&blob).unwrap();
        assert_eq!(
            decoded["Amount"],
            serde_json::json!({
                "mpt_issuance_id": "05F9CB84F8EA2AFC8370A32E2BCDF7F0C78E81BB0DE1515E",
                "value": "2"
            })
        );
        assert_eq!(decoded["Fee"], "12");
        assert_eq!(crate::binary::encode(&decoded).unwrap(), blob);
    }

    #[test]
    fn mpt_amount_rejects_invalid_value_id_and_truncation() {
        let id = "11".repeat(24);
        for value in ["-0", "9223372036854775808", "1.5"] {
            let tx = serde_json::json!({"Amount": {"mpt_issuance_id": id, "value": value}});
            assert!(crate::binary::encode(&tx).is_err());
        }
        let tx = serde_json::json!({"Amount": {"mpt_issuance_id": "AB", "value": "1"}});
        assert!(crate::binary::encode(&tx).is_err());

        let tx = serde_json::json!({"Amount": {"mpt_issuance_id": id, "value": "1"}});
        let mut encoded = crate::binary::encode(&tx).unwrap();
        encoded.pop();
        assert!(crate::binary::decode(&encoded).is_err());
    }

    #[test]
    fn serialize_number_zero() {
        let mut s = BinarySerializer::new();
        s.serialize_number(&Value::String("0".to_string())).unwrap();
        let bytes = s.into_bytes();
        // STNumber zero = int64(0) || int32(0) = 12 zero bytes.
        assert_eq!(bytes, vec![0u8; 12]);
    }

    #[test]
    fn serialize_number_matches_rippled_stnumber() {
        // rippled serializes 123000000 as mantissa 1230000000000000000 (0x1111D67BB1BB0000)
        // exponent -10 (0xFFFFFFF6).
        let mut s = BinarySerializer::new();
        s.serialize_number(&Value::String("123000000".to_string()))
            .unwrap();
        assert_eq!(
            hex::encode_upper(s.into_bytes()),
            "1111D67BB1BB0000FFFFFFF6"
        );
    }

    #[test]
    fn number_roundtrip() {
        use super::super::parser::BinaryParser;

        for value_str in &["1.5", "0", "-42.7", "1000000", "-0.001"] {
            let mut s = BinarySerializer::new();
            s.serialize_number(&Value::String(value_str.to_string()))
                .unwrap();
            let bytes = s.into_bytes();

            let mut p = BinaryParser::new(&bytes);
            let parsed = p.parse_number().unwrap();
            let parsed_str = parsed.as_str().unwrap();

            // Verify round-trip by comparing numeric values
            let original: f64 = value_str.parse().unwrap();
            let roundtripped: f64 = parsed_str.parse().unwrap();
            assert!(
                (original - roundtripped).abs() < 1e-10,
                "Number round-trip failed for {value_str}: got {parsed_str}"
            );
        }
    }

    #[test]
    fn delegate_set_permission_string() {
        let tx = serde_json::json!({
            "TransactionType": "DelegateSet",
            "Account": "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh",
            "Authorize": "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN",
            "Fee": "10",
            "Sequence": 1,
            "Permissions": [{"Permission": {"PermissionValue": "Payment"}}],
        });
        let mut s = BinarySerializer::new();
        s.serialize_object(&tx, false)
            .expect("DelegateSet with string PermissionValue must encode");
        assert!(!s.into_bytes().is_empty());
    }

    #[test]
    fn xchain_bridge_roundtrip() {
        use super::super::parser::BinaryParser;

        let bridge = serde_json::json!({
            "LockingChainDoor": "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh",
            "IssuingChainDoor": "r9cZA1mLK5R5Am25ArfXFmqgNwjZgnfk59",
            "LockingChainIssue": {"currency": "XRP"},
            "IssuingChainIssue": {"currency": "XRP"}
        });

        let tx = serde_json::json!({
            "TransactionType": "XChainCreateBridge",
            "Account": "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh",
            "XChainBridge": bridge,
            "SignatureReward": "100",
            "Fee": "12",
            "Sequence": 1,
        });

        let mut s = BinarySerializer::new();
        s.serialize_object(&tx, false).unwrap();
        let bytes = s.into_bytes();

        let mut p = BinaryParser::new(&bytes);
        let parsed = p.parse_object().unwrap();

        assert_eq!(
            parsed["XChainBridge"]["LockingChainDoor"],
            tx["XChainBridge"]["LockingChainDoor"]
        );
        assert_eq!(
            parsed["XChainBridge"]["IssuingChainDoor"],
            tx["XChainBridge"]["IssuingChainDoor"]
        );
    }
}
