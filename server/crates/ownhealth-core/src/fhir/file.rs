//! Read or verify the top-level resources in a FHIR JSON or NDJSON file. The importer
//! expands Bundles and decides which records can be filed.

use std::fmt;
use std::io::{self, BufRead, Read};

use serde::Deserialize;
use serde::de::{self, DeserializeOwned, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Number, Value};

use crate::{Error, Result};

/// Pass each resource to `visit` with its one-based line number for NDJSON.
pub fn read(reader: impl BufRead, ndjson: bool, mut visit: impl FnMut(Option<usize>, Value)) -> Result<()> {
    read_resources(reader, ndjson, |line, resource: Value| {
        let header = ResourceHeader {
            fhir_type: is_fhir_type(resource.get("resourceType").and_then(Value::as_str)),
            genome_facts: is_genome_facts(resource.get("schema").and_then(Value::as_str)),
        };
        check_resource(line, header)?;
        visit(line, resource);
        Ok(())
    })
}

/// Check the same framing and resource rules as ingestion without keeping the JSON tree.
/// Serde keeps scratch space for individual tokens as it walks the file.
pub fn verify(reader: impl BufRead, ndjson: bool) -> Result<()> {
    read_resources(reader, ndjson, check_resource)
}

fn read_resources<T: DeserializeOwned>(
    mut reader: impl BufRead,
    ndjson: bool,
    mut visit: impl FnMut(Option<usize>, T) -> Result<()>,
) -> Result<()> {
    if !ndjson {
        return visit(None, serde_json::from_reader(reader).map_err(parse_error)?);
    }

    let mut number = 0;
    let mut found = false;
    while !reader.fill_buf()?.is_empty() {
        number += 1;
        let mut line = Line::new(&mut reader);
        match serde_json::from_reader(&mut line) {
            Ok(resource) => {
                visit(Some(number), resource)?;
                found = true;
            }
            Err(error) => {
                // A whitespace-only line may contain ASCII whitespace that JSON rejects.
                if !error.is_io() && !line.nonblank {
                    io::copy(&mut line, &mut io::sink())?;
                }
                if error.is_io() || line.nonblank {
                    return Err(parse_error(error));
                }
            }
        }
        // Count LF, CRLF and CR as one separator each.
        if let Some(&separator) = reader.fill_buf()?.first() {
            reader.consume(1);
            if separator == b'\r' && reader.fill_buf()?.first() == Some(&b'\n') {
                reader.consume(1);
            }
        }
    }
    if !found {
        return Err(not_resource(None));
    }
    Ok(())
}

// Present one NDJSON line as a reader. Scan each buffer for the separator once,
// even when serde_json reads one byte at a time.
struct Line<'a, R> {
    reader: &'a mut R,
    remaining: usize,
    complete: bool,
    nonblank: bool,
}

impl<'a, R> Line<'a, R> {
    fn new(reader: &'a mut R) -> Self {
        Self {
            reader,
            remaining: 0,
            complete: false,
            nonblank: false,
        }
    }
}

impl<R: BufRead> Read for Line<'_, R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 && !self.complete {
            let buffer = self.reader.fill_buf()?;
            let end = buffer.iter().position(|byte| matches!(byte, b'\r' | b'\n'));
            self.remaining = end.unwrap_or(buffer.len());
            self.complete = end.is_some() || buffer.is_empty();
        }
        let count = output.len().min(self.remaining);
        if count == 0 {
            return Ok(0);
        }
        let count = self.reader.read(&mut output[..count])?;
        self.remaining -= count;
        self.nonblank = self.nonblank || output[..count].iter().any(|byte| !byte.is_ascii_whitespace());
        Ok(count)
    }
}

fn parse_error(error: serde_json::Error) -> Error {
    if error.is_io() {
        return io::Error::from(error).into();
    }
    Error::Invalid(error.to_string())
}

#[derive(Default)]
struct ResourceHeader {
    fhir_type: bool,
    genome_facts: bool,
}

fn is_fhir_type(value: Option<&str>) -> bool {
    value.is_some_and(|name| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_alphabetic()))
}

fn is_genome_facts(value: Option<&str>) -> bool {
    value.is_some_and(|schema| schema.starts_with("ownhealth.genome-facts/"))
}

fn check_resource(number: Option<usize>, header: ResourceHeader) -> Result<()> {
    if header.fhir_type && !header.genome_facts {
        return Ok(());
    }
    Err(not_resource(number))
}

fn not_resource(number: Option<usize>) -> Error {
    let at = number.map_or_else(|| "/".to_string(), |number| format!("L{number}"));
    Error::Invalid(format!("not a FHIR resource at {at}"))
}

#[derive(Deserialize)]
#[serde(field_identifier)]
enum Field {
    #[serde(rename = "resourceType")]
    ResourceType,
    #[serde(rename = "schema")]
    Schema,
    // The workspace enables serde_json's arbitrary_precision and raw_value features.
    // Value recognizes these private markers when they are the first key in a map.
    #[serde(rename = "$serde_json::private::Number")]
    Number,
    #[serde(rename = "$serde_json::private::RawValue")]
    RawValue,
    #[serde(other)]
    Other,
}

impl<'de> Deserialize<'de> for ResourceHeader {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        Scan::Header.deserialize(deserializer)
    }
}

enum Scan {
    Header,
    ResourceType,
    Schema,
    Skip,
}

impl<'de> DeserializeSeed<'de> for Scan {
    type Value = ResourceHeader;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error> {
        // Use the regular serde_json value parser even for discarded fields. Its ignored-value
        // path can skip checks such as UTF-8 validation and the usual nesting limit.
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Scan {
    type Value = ResourceHeader;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<Self::Value, E> {
        Ok(ResourceHeader {
            fhir_type: matches!(self, Self::ResourceType) && is_fhir_type(Some(value)),
            genome_facts: matches!(self, Self::Schema) && is_genome_facts(Some(value)),
        })
    }

    fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
        Ok(ResourceHeader::default())
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
        self.visit_unit()
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
        self.visit_unit()
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
        self.visit_unit()
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
        self.visit_unit()
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error> {
        while seq.next_element_seed(Self::Skip)?.is_some() {}
        Ok(ResourceHeader::default())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Self::Value, A::Error> {
        let mut field = map.next_key::<Field>()?;
        match field {
            Some(Field::Number) => {
                map.next_value::<String>()?
                    .parse::<Number>()
                    .map_err(de::Error::custom)?;
                return Ok(ResourceHeader::default());
            }
            Some(Field::RawValue) => {
                let value: String = map.next_value()?;
                let mut decoder = serde_json::Deserializer::from_str(&value);
                let header = self.deserialize(&mut decoder).map_err(de::Error::custom)?;
                decoder.end().map_err(de::Error::custom)?;
                return Ok(header);
            }
            _ => {}
        }

        let mut header = ResourceHeader::default();
        while let Some(key) = field {
            match (&self, key) {
                (Self::Header, Field::ResourceType) => {
                    header.fhir_type = map.next_value_seed(Self::ResourceType)?.fhir_type;
                }
                (Self::Header, Field::Schema) => {
                    header.genome_facts = map.next_value_seed(Self::Schema)?.genome_facts;
                }
                _ => {
                    map.next_value_seed(Self::Skip)?;
                }
            }
            field = map.next_key()?;
        }
        Ok(header)
    }
}

#[cfg(test)]
mod tests {
    use std::io::BufReader;

    use super::{read, verify};

    #[test]
    fn verification_and_ingestion_agree_on_json_resources() {
        let cases: &[(&[u8], bool)] = &[
            (
                br#"{"entry":[{"n":1.013e900}],"resource\u0054ype":"\u0042undle"}"#,
                true,
            ),
            (
                br#"{"resourceType":7,"resourceType":"Bundle","schema":"ownhealth.genome-facts/1","schema":null}"#,
                true,
            ),
            (br#"{"resourceType":"Bundle","resourceType":7}"#, false),
            (
                br#"{"resourceType":"Bundle","schema":"ownhealth.genome-facts/1"}"#,
                false,
            ),
            (br#"{"nested":{"resourceType":"Bundle"}}"#, false),
            (br#"[{"resourceType":"Bundle"}]"#, false),
            (br#"{"resourceType":"Bundle"} {}"#, false),
            (br#"{"resourceType":"Bundle","entry":[null,]}"#, false),
            (br#"{"resourceType":"Bundle","note":"\uD800"}"#, false),
            (b"{\"resourceType\":\"Bundle\",\"note\":\"\xff\"}", false),
            (
                br#"{"resourceType":"Bundle","n":{"$serde_json::private::Number":"x"}}"#,
                false,
            ),
            (
                br#"{"$serde_json::private::RawValue":"{\"resourceType\":\"Bundle\"}"}"#,
                true,
            ),
        ];
        for &(input, accepted) in cases {
            assert_eq!(verify(input, false).is_ok(), accepted, "{input:?}");
            assert_eq!(read(input, false, |_, _| {}).is_ok(), accepted, "{input:?}");
        }
        let deeply_nested = format!(
            r#"{{"resourceType":"Bundle","entry":{}null{}}}"#,
            "[".repeat(128),
            "]".repeat(128)
        );
        assert!(verify(deeply_nested.as_bytes(), false).is_err());
        assert!(read(deeply_nested.as_bytes(), false, |_, _| {}).is_err());
    }

    #[test]
    fn verification_and_ingestion_agree_on_ndjson_lines() -> crate::Result<()> {
        let input = b"\x0c\r\n{\"resourceType\":\"Patient\"}\r{\"resourceType\":\"Bundle\"}\n";
        let mut lines = Vec::new();
        read(BufReader::with_capacity(3, &input[..]), true, |line, _| {
            lines.push(line)
        })?;
        assert_eq!(lines, [Some(2), Some(3)]);
        verify(BufReader::with_capacity(3, &input[..]), true)?;
        for input in [
            b"\x0c\r\n \t".as_slice(),
            b"{\"resourceType\":\"Bundle\"}\r\x0c{\"resourceType\":\"Patient\"}",
            b"{\"resourceType\":\"Bundle\"}\r{\"resourceType\":\n\"Patient\"}",
        ] {
            assert!(verify(input, true).is_err(), "{input:?}");
            assert!(read(input, true, |_, _| {}).is_err(), "{input:?}");
        }
        Ok(())
    }
}
