//! Binary Cap'n Proto wire codec for the control socket and HUD summon socket.

use std::io::Cursor;

use capnp::message::{Builder, ReaderOptions};
use capnp::serialize;
use serde_json::Value;

use crate::frame::{FrameError, Framing};
use crate::rpc::{Error, JsonRpcError, JsonRpcId, JsonRpcRequest, JsonRpcResponse, Notification};
use crate::vissue_wire_capnp::{SummonAction, rpc_envelope, rpc_id, rpc_response, summon_request};

/// Decoded control-socket envelope carried inside a Cap'n Proto frame.
#[derive(Debug, Clone, PartialEq)]
pub enum WireMessage {
    /// Client request (with an id).
    Request(JsonRpcRequest),
    /// Server response (result or error).
    Response(JsonRpcResponse),
    /// One-way notification (no id).
    Notification(Notification),
}

/// Summon verb encoded on the HUD Unix socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummonVerb {
    /// Map the HUD window.
    Show,
    /// Unmap the HUD window.
    Hide,
    /// Toggle mapped state.
    Toggle,
}

fn write_rpc_id(id: Option<&JsonRpcId>, mut dst: rpc_id::Builder<'_>) {
    match id {
        None => dst.set_none(()),
        Some(JsonRpcId::Null) => dst.set_null_val(()),
        Some(JsonRpcId::Number(n)) => dst.set_number(*n),
        Some(JsonRpcId::String(s)) => dst.set_text(s),
    }
}

fn read_rpc_id(reader: rpc_id::Reader<'_>) -> Result<Option<JsonRpcId>, Error> {
    match reader.which().map_err(|e| Error::Capnp(e.into()))? {
        rpc_id::None(()) => Ok(None),
        rpc_id::NullVal(()) => Ok(Some(JsonRpcId::Null)),
        rpc_id::Number(n) => Ok(Some(JsonRpcId::Number(n))),
        rpc_id::Text(res) => {
            let text = res?
                .to_str()
                .map_err(|e| capnp::Error::failed(e.to_string()))?;
            Ok(Some(JsonRpcId::String(text.to_string())))
        }
    }
}

/// Encode a JSON-RPC request or notification into a Cap'n Proto `RpcEnvelope`.
///
/// # Errors
///
/// Returns an error if params serialization or Cap'n Proto serialization fails.
pub fn encode_request_capnp(req: &JsonRpcRequest) -> Result<Vec<u8>, Error> {
    let mut message = Builder::new_default();
    let env = message.init_root::<rpc_envelope::Builder<'_>>();
    if req.is_notification() {
        let mut note = env.init_notification();
        note.set_method(&req.method);
        if let Some(params) = &req.params {
            note.set_has_params(true);
            note.set_params_json(serde_json::to_string(params)?);
        } else {
            note.set_has_params(false);
        }
    } else {
        let mut r = env.init_request();
        write_rpc_id(req.id.as_ref(), r.reborrow().init_id());
        r.set_method(&req.method);
        if let Some(params) = &req.params {
            r.set_has_params(true);
            r.set_params_json(serde_json::to_string(params)?);
        } else {
            r.set_has_params(false);
        }
    }
    let mut out = Vec::new();
    serialize::write_message(&mut out, &message)?;
    Ok(out)
}

/// Encode a JSON-RPC response into a Cap'n Proto `RpcEnvelope`.
///
/// # Errors
///
/// Returns an error if payload serialization or Cap'n Proto serialization fails.
pub fn encode_response_capnp(resp: &JsonRpcResponse) -> Result<Vec<u8>, Error> {
    let mut message = Builder::new_default();
    let env = message.init_root::<rpc_envelope::Builder<'_>>();
    let mut r = env.init_response();
    write_rpc_id(resp.id.as_ref(), r.reborrow().init_id());
    if let Some(err) = &resp.error {
        let mut e = r.init_error();
        e.set_code(err.code);
        e.set_message(&err.message);
        if let Some(data) = &err.data {
            e.set_has_data(true);
            e.set_data_json(serde_json::to_string(data)?);
        } else {
            e.set_has_data(false);
        }
    } else if let Some(result) = &resp.result {
        r.set_result_json(serde_json::to_string(result)?);
    } else {
        r.set_empty(());
    }
    let mut out = Vec::new();
    serialize::write_message(&mut out, &message)?;
    Ok(out)
}

/// Encode a typed [`Notification`] into a Cap'n Proto `RpcEnvelope`.
///
/// # Errors
///
/// Returns an error if params serialization or Cap'n Proto serialization fails.
pub fn encode_notification_capnp(note: &Notification) -> Result<Vec<u8>, Error> {
    let mut message = Builder::new_default();
    let env = message.init_root::<rpc_envelope::Builder<'_>>();
    let mut n = env.init_notification();
    n.set_method(note.method());
    n.set_has_params(true);
    n.set_params_json(serde_json::to_string(&note.to_params())?);
    let mut out = Vec::new();
    serialize::write_message(&mut out, &message)?;
    Ok(out)
}

/// Decode a Cap'n Proto `RpcEnvelope` into a [`WireMessage`].
///
/// # Errors
///
/// Returns an error if the bytes are not a valid Cap'n Proto message, if any
/// text field is not UTF-8, or if an embedded JSON payload fails to parse.
pub fn decode_envelope_capnp(bytes: &[u8]) -> Result<WireMessage, Error> {
    let mut cursor = Cursor::new(bytes);
    let reader = serialize::read_message(&mut cursor, ReaderOptions::new())?;
    let env = reader.get_root::<rpc_envelope::Reader<'_>>()?;
    match env.which().map_err(|e| Error::Capnp(e.into()))? {
        rpc_envelope::Request(res) => {
            let r = res?;
            let id = read_rpc_id(r.get_id()?)?;
            let method = r
                .get_method()?
                .to_str()
                .map_err(|e| capnp::Error::failed(e.to_string()))?
                .to_string();
            let params = if r.get_has_params() {
                let raw = r
                    .get_params_json()?
                    .to_str()
                    .map_err(|e| capnp::Error::failed(e.to_string()))?;
                Some(serde_json::from_str::<Value>(raw)?)
            } else {
                None
            };
            Ok(WireMessage::Request(JsonRpcRequest {
                jsonrpc: "2.0".into(),
                id,
                method,
                params,
            }))
        }
        rpc_envelope::Response(res) => {
            let r = res?;
            let id = read_rpc_id(r.get_id()?)?;
            let (result, error) = match r.which().map_err(|e| Error::Capnp(e.into()))? {
                rpc_response::ResultJson(raw_res) => {
                    let raw = raw_res?
                        .to_str()
                        .map_err(|e| capnp::Error::failed(e.to_string()))?;
                    (Some(serde_json::from_str::<Value>(raw)?), None)
                }
                rpc_response::Error(err_res) => {
                    let e = err_res?;
                    let message = e
                        .get_message()?
                        .to_str()
                        .map_err(|err| capnp::Error::failed(err.to_string()))?
                        .to_string();
                    let data = if e.get_has_data() {
                        let raw = e
                            .get_data_json()?
                            .to_str()
                            .map_err(|err| capnp::Error::failed(err.to_string()))?;
                        Some(serde_json::from_str::<Value>(raw)?)
                    } else {
                        None
                    };
                    (
                        None,
                        Some(JsonRpcError {
                            code: e.get_code(),
                            message,
                            data,
                        }),
                    )
                }
                rpc_response::Empty(()) => (None, None),
            };
            Ok(WireMessage::Response(JsonRpcResponse {
                jsonrpc: "2.0".into(),
                id,
                result,
                error,
            }))
        }
        rpc_envelope::Notification(res) => {
            let n = res?;
            let method = n
                .get_method()?
                .to_str()
                .map_err(|e| capnp::Error::failed(e.to_string()))?;
            let params = if n.get_has_params() {
                let raw = n
                    .get_params_json()?
                    .to_str()
                    .map_err(|e| capnp::Error::failed(e.to_string()))?;
                serde_json::from_str::<Value>(raw)?
            } else {
                Value::Null
            };
            Ok(WireMessage::Notification(Notification::parse(
                method, params,
            )))
        }
    }
}

/// Decode a request payload according to `framing` (JSONL/Headers or Cap'n Proto).
///
/// # Errors
///
/// Returns an error if the frame payload cannot be decoded as a JSON-RPC
/// request or notification.
pub fn decode_request_payload(payload: &[u8], framing: Framing) -> Result<JsonRpcRequest, Error> {
    match framing {
        Framing::Capnp => match decode_envelope_capnp(payload)? {
            WireMessage::Request(req) => Ok(req),
            WireMessage::Notification(note) => Ok(JsonRpcRequest::notification(
                note.method(),
                note.to_params(),
            )),
            WireMessage::Response(_) => Err(Error::Frame(FrameError::InvalidCapnpFrame)),
        },
        Framing::Jsonl | Framing::Headers => {
            let value: Value = serde_json::from_slice(payload)?;
            Ok(serde_json::from_value(value)?)
        }
    }
}

/// Encode a response payload according to `framing` (JSONL/Headers or Cap'n Proto).
///
/// # Errors
///
/// Returns an error if encoding the response fails.
pub fn encode_response_payload(resp: &JsonRpcResponse, framing: Framing) -> Result<Vec<u8>, Error> {
    match framing {
        Framing::Capnp => encode_response_capnp(resp),
        Framing::Jsonl | Framing::Headers => Ok(serde_json::to_vec(resp)?),
    }
}

/// Encode a HUD summon request into a Cap'n Proto `SummonRequest`.
///
/// # Errors
///
/// Returns an error if Cap'n Proto serialization fails.
pub fn encode_summon_capnp(verb: SummonVerb, token: Option<&str>) -> Result<Vec<u8>, Error> {
    let mut message = Builder::new_default();
    let mut req = message.init_root::<summon_request::Builder<'_>>();
    req.set_action(match verb {
        SummonVerb::Show => SummonAction::Show,
        SummonVerb::Hide => SummonAction::Hide,
        SummonVerb::Toggle => SummonAction::Toggle,
    });
    match (verb, token) {
        (SummonVerb::Hide, _) | (_, None) => req.set_has_token(false),
        (_, Some(tok)) => {
            req.set_has_token(true);
            req.set_token(tok);
        }
    }
    let mut out = Vec::new();
    serialize::write_message(&mut out, &message)?;
    Ok(out)
}

/// Decode a Cap'n Proto `SummonRequest` into `(verb, optional token)`.
///
/// # Errors
///
/// Returns an error if the bytes are not a valid Cap'n Proto `SummonRequest`
/// or the token is not valid UTF-8.
pub fn decode_summon_capnp(bytes: &[u8]) -> Result<(SummonVerb, Option<String>), Error> {
    let mut cursor = Cursor::new(bytes);
    let reader = serialize::read_message(&mut cursor, ReaderOptions::new())?;
    let req = reader.get_root::<summon_request::Reader<'_>>()?;
    let verb = match req.get_action().map_err(|e| Error::Capnp(e.into()))? {
        SummonAction::Show => SummonVerb::Show,
        SummonAction::Hide => SummonVerb::Hide,
        SummonAction::Toggle => SummonVerb::Toggle,
    };
    let token = if matches!(verb, SummonVerb::Hide) || !req.get_has_token() {
        None
    } else {
        let tok = req
            .get_token()?
            .to_str()
            .map_err(|e| capnp::Error::failed(e.to_string()))?;
        Some(tok.to_string())
    };
    Ok((verb, token))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::{NOTIFY_VAULT_CHANGED, VaultChanged};
    use serde_json::json;

    #[test]
    fn capnp_request_response_and_notification_roundtrip() {
        let req = JsonRpcRequest::call(
            JsonRpcId::Number(7),
            "issue/update",
            json!({"id": "a-1", "weight": 0.75, "edge": "parent"}),
        );
        let bytes = encode_request_capnp(&req).unwrap();
        assert_eq!(
            decode_envelope_capnp(&bytes).unwrap(),
            WireMessage::Request(req)
        );

        let resp_ok =
            JsonRpcResponse::ok(Some(JsonRpcId::String("s1".into())), json!({"ok": true}));
        let bytes = encode_response_capnp(&resp_ok).unwrap();
        assert_eq!(
            decode_envelope_capnp(&bytes).unwrap(),
            WireMessage::Response(resp_ok)
        );

        let resp_err = JsonRpcResponse::err(
            Some(JsonRpcId::Null),
            JsonRpcError {
                code: -32602,
                message: "bad weight".into(),
                data: Some(json!({"field": "weight"})),
            },
        );
        let bytes = encode_response_capnp(&resp_err).unwrap();
        assert_eq!(
            decode_envelope_capnp(&bytes).unwrap(),
            WireMessage::Response(resp_err)
        );

        let note = Notification::VaultChanged(VaultChanged {
            generation: 5,
            revision: 9,
            projects: vec!["atlas".into()],
            ids: None,
        });
        let bytes = encode_notification_capnp(&note).unwrap();
        match decode_envelope_capnp(&bytes).unwrap() {
            WireMessage::Notification(got) => {
                assert_eq!(got.method(), NOTIFY_VAULT_CHANGED);
                assert_eq!(got.to_params()["revision"], 9);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn capnp_summon_roundtrip_and_hide_strips_token() {
        let bytes = encode_summon_capnp(SummonVerb::Toggle, Some("tok-42")).unwrap();
        assert_eq!(
            decode_summon_capnp(&bytes).unwrap(),
            (SummonVerb::Toggle, Some("tok-42".into()))
        );
        let bytes = encode_summon_capnp(SummonVerb::Hide, Some("ignored")).unwrap();
        assert_eq!(
            decode_summon_capnp(&bytes).unwrap(),
            (SummonVerb::Hide, None)
        );
        let bytes = encode_summon_capnp(SummonVerb::Show, None).unwrap();
        assert_eq!(
            decode_summon_capnp(&bytes).unwrap(),
            (SummonVerb::Show, None)
        );
    }
}
