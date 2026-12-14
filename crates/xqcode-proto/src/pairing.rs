use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Single-use cryptographic pairing ticket presented to a mobile/remote companion device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingTicket {
    pub ticket_id: Uuid,
    pub token: String,
    pub pairing_uri: String,
    pub host_name: String,
    pub endpoint: String,
    pub expires_at: DateTime<Utc>,
    pub single_use: bool,
    pub qr_ascii: String,
    pub qr_matrix: Vec<Vec<bool>>,
}

/// Persistent record of a paired companion device authorized to talk to `xqcd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedDevice {
    pub device_id: Uuid,
    pub device_name: String,
    pub platform: String,
    pub paired_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    #[serde(default)]
    pub revoked: bool,
}

/// Live status of the local on-device microphone capture + speech-to-text pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct VoiceCaptureStatus {
    pub recording: bool,
    pub backend: String,
    pub stt_provider: String,
    pub stt_available: bool,
    pub duration_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DaemonEvent, DaemonRequest, RpcEnvelope, WireMessage, new_id};

    #[test]
    fn pairing_and_voice_types_serde_roundtrip() {
        let now = Utc::now();
        let ticket = PairingTicket {
            ticket_id: new_id(),
            token: "abc123_XYZ-09".to_string(),
            pairing_uri: "xqcode://pair?host=studio&endpoint=http%3A%2F%2F127.0.0.1%3A7500&token=abc123_XYZ-09&exp=1900000000".to_string(),
            host_name: "studio".to_string(),
            endpoint: "http://127.0.0.1:7500".to_string(),
            expires_at: now,
            single_use: true,
            qr_ascii: "██\n██".to_string(),
            qr_matrix: vec![vec![true, false], vec![false, true]],
        };
        let encoded = serde_json::to_string(&ticket).unwrap();
        let decoded: PairingTicket = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, ticket);

        let device = PairedDevice {
            device_id: new_id(),
            device_name: "iPhone 16 Pro".to_string(),
            platform: "ios".to_string(),
            paired_at: now,
            last_seen_at: now,
            revoked: false,
        };
        let encoded = serde_json::to_string(&device).unwrap();
        let decoded: PairedDevice = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, device);

        let voice = VoiceCaptureStatus {
            recording: true,
            backend: "sox/rec".to_string(),
            stt_provider: "whisper-cli".to_string(),
            stt_available: true,
            duration_ms: 1450,
        };
        let encoded = serde_json::to_string(&voice).unwrap();
        let decoded: VoiceCaptureStatus = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, voice);
    }

    #[test]
    fn phase3_rpc_requests_and_events_serde_roundtrip() {
        let sid = new_id();
        let did = new_id();
        let now = Utc::now();

        let requests = vec![
            DaemonRequest::CreatePairingTicket {
                ttl_secs: Some(300),
                label: Some("iPhone".to_string()),
            },
            DaemonRequest::RedeemPairingTicket {
                token: "tok_123".to_string(),
                device_name: "Jason's iPhone".to_string(),
                platform: "ios".to_string(),
            },
            DaemonRequest::ListPairedDevices,
            DaemonRequest::RevokePairedDevice { device_id: did },
            DaemonRequest::VoiceStatus,
            DaemonRequest::StartVoiceCapture,
            DaemonRequest::StopVoiceCapture {
                session_id: Some(sid),
                auto_send: true,
            },
            DaemonRequest::TranscribeVoiceFile {
                audio_path: "/tmp/voice.wav".to_string(),
                session_id: Some(sid),
                auto_send: false,
            },
        ];

        for (idx, req) in requests.into_iter().enumerate() {
            let env = RpcEnvelope {
                id: idx as u64 + 1,
                request: req,
            };
            let json = serde_json::to_string(&env).unwrap();
            let parsed: RpcEnvelope = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, env);
        }

        let events = vec![
            DaemonEvent::PairedDevicesUpdated {
                devices: vec![PairedDevice {
                    device_id: did,
                    device_name: "Pixel".to_string(),
                    platform: "android".to_string(),
                    paired_at: now,
                    last_seen_at: now,
                    revoked: false,
                }],
            },
            DaemonEvent::VoiceCaptureStateChanged {
                status: VoiceCaptureStatus {
                    recording: true,
                    backend: "ffmpeg".to_string(),
                    stt_provider: "whisper-cli".to_string(),
                    stt_available: true,
                    duration_ms: 420,
                },
            },
            DaemonEvent::VoiceTranscriptReady {
                raw_transcript: "astrid swarm it harder".to_string(),
                normalized_prompt: "Astra'd swarm it harder".to_string(),
                session_id: Some(sid),
            },
        ];

        for ev in events {
            let wire = WireMessage::Event(ev);
            let json = serde_json::to_string(&wire).unwrap();
            let parsed: WireMessage = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, wire);
        }
    }
}
