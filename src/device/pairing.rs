//! Pairing with a USB-connected iPhone.
//!
//! The pairing implementation in `idevice` 0.1.68 builds an invalid
//! certificate chain: it issues the host and device certificates as
//! self-signed CAs and sends the root certificate as the host certificate.
//! iOS answers the first `Pair` with `PairingDialogResponsePending`, shows the
//! Trust dialog, and then rejects the record with `InvalidPairRecord`.
//!
//! This module implements the same protocol against the documented behaviour
//! of libimobiledevice and pymobiledevice3:
//!
//! * a root CA, a host leaf, and a device leaf, each signed by the root;
//! * only `DeviceCertificate`, `HostCertificate`, `HostID`, `RootCertificate`,
//!   and `SystemBUID` in the request (never private keys or the Wi-Fi MAC);
//! * `PairingDialogResponsePending` retried on the same lockdown connection.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use idevice::{Idevice, ReadWrite};
use plist::{Dictionary, Value};
use rsa::{
    RsaPrivateKey, RsaPublicKey,
    pkcs1::DecodeRsaPublicKey,
    pkcs1v15::SigningKey,
    pkcs8::{DecodePublicKey, EncodePrivateKey, LineEnding, SubjectPublicKeyInfo},
    rand_core::OsRng,
    sha2::Sha256,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use x509_cert::{
    builder::{Builder, CertificateBuilder, Profile},
    der::{EncodePem, referenced::OwnedToRef},
    ext::pkix::{BasicConstraints, KeyUsage, KeyUsages, SubjectKeyIdentifier},
    name::Name,
    serial_number::SerialNumber,
    time::{Time, Validity},
};

use crate::model::Progress;

const LABEL: &str = "iUtil";
const PAIR_TIMEOUT: Duration = Duration::from_secs(180);
const PAIR_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Certificate lifetime: ten years, matching libimobiledevice.
const CERT_LIFETIME: Duration = Duration::from_secs(60 * 60 * 24 * 365 * 10);
/// Back-date certificates slightly so a small clock difference between the PC
/// and the iPhone cannot make them "not yet valid".
const CERT_CLOCK_SKEW: Duration = Duration::from_secs(60);

/// Ask the iPhone to trust this computer and return a pairing record.
///
/// `idevice` must be a connection to the lockdown port. The returned record
/// includes the host and root private keys and can be cached with
/// `UsbmuxdConnection::save_pair_record`.
pub async fn pair(
    idevice: Idevice,
    system_buid: String,
    udid: &str,
    on_progress: &mut (dyn FnMut(Progress) + Send),
) -> Result<idevice::pairing_file::PairingFile> {
    let mut socket = idevice
        .get_socket()
        .ok_or_else(|| anyhow!("The connection to the iPhone's pairing service closed"))?;

    let device_public_key = get_value(&mut socket, "DevicePublicKey").await?;
    let device_public_key = device_public_key
        .as_data()
        .ok_or_else(|| anyhow!("The iPhone did not send its public key"))?;

    // Wi-Fi is optional (for example on an Apple Watch), so a failure here is
    // not fatal.
    let wifi_mac_address = match get_value(&mut socket, "WiFiAddress").await {
        Ok(value) => value.as_string().map(str::to_owned),
        Err(_) => None,
    };

    on_progress(Progress {
        fraction: 0.0,
        message: "Waiting for you to trust this computer on the iPhone...".to_owned(),
    });

    let certificates = Certificates::generate(device_public_key)?;
    let host_id = new_host_id();

    let request = pair_request(&host_id, &system_buid, &certificates);
    let response = exchange_pair(&mut socket, &request).await?;
    let escrow_bag = response
        .get("EscrowBag")
        .and_then(Value::as_data)
        .map(<[u8]>::to_vec);

    local_pairing_file(
        udid,
        host_id,
        system_buid,
        certificates,
        escrow_bag,
        wifi_mac_address.unwrap_or_default(),
    )
}

/// The certificate chain used for one pairing attempt.
struct Certificates {
    device_certificate: String,
    host_certificate: String,
    root_certificate: String,
    host_private_key: Vec<u8>,
    root_private_key: Vec<u8>,
}

impl Certificates {
    /// Build a root CA, a host leaf, and a device leaf for the iPhone's key.
    ///
    /// The shape matches libimobiledevice's `userpref.c`: empty subject and
    /// issuer names, serial 0, SHA-256 signatures, `BasicConstraints` on every
    /// certificate, `KeyUsage` on the leaves, and a `SubjectKeyIdentifier` on
    /// the device certificate only.
    fn generate(device_public_key_pem: &[u8]) -> Result<Self> {
        let device_public_key = parse_device_public_key(device_public_key_pem)?;
        let mut rng = OsRng;
        let root_key = RsaPrivateKey::new(&mut rng, 2048)
            .context("Unable to create a certificate key for pairing")?;
        let host_key = RsaPrivateKey::new(&mut rng, 2048)
            .context("Unable to create a certificate key for pairing")?;

        let validity = validity_window()?;
        let root_name = Name::default();
        let issuer = Some(root_name.clone());

        let root = self_signed_root(&root_key, validity)?;
        let host_public_key = RsaPublicKey::from(&host_key);
        let host = leaf_certificate(
            &host_public_key,
            &root_key,
            issuer.clone(),
            validity,
            &root_name,
            None,
        )?;
        let device = leaf_certificate(
            &device_public_key,
            &root_key,
            issuer,
            validity,
            &root_name,
            Some(SubjectKeyIdentifier::try_from(
                SubjectPublicKeyInfo::from_key(device_public_key.clone())
                    .context("Unable to encode the iPhone's public key")?
                    .owned_to_ref(),
            )?),
        )?;

        Ok(Self {
            device_certificate: device,
            host_certificate: host,
            root_certificate: root,
            host_private_key: host_key
                .to_pkcs8_pem(LineEnding::LF)
                .context("Unable to encode the host private key")?
                .as_bytes()
                .to_vec(),
            root_private_key: root_key
                .to_pkcs8_pem(LineEnding::LF)
                .context("Unable to encode the root private key")?
                .as_bytes()
                .to_vec(),
        })
    }
}

fn parse_device_public_key(pem: &[u8]) -> Result<RsaPublicKey> {
    let pem =
        std::str::from_utf8(pem).context("The iPhone sent a public key that is not valid text")?;

    RsaPublicKey::from_public_key_pem(pem)
        .or_else(|_| RsaPublicKey::from_pkcs1_pem(pem))
        .context("The iPhone sent an unusable public key")
}

fn validity_window() -> Result<Validity> {
    let now = std::time::SystemTime::now();
    let not_before = now
        .checked_sub(CERT_CLOCK_SKEW)
        .context("The system clock is set too far in the past")?;
    let not_after = now
        .checked_add(CERT_LIFETIME)
        .context("The system clock is set too far in the future")?;

    Ok(Validity {
        not_before: Time::try_from(not_before)
            .context("Unable to encode the certificate start date")?,
        not_after: Time::try_from(not_after)
            .context("Unable to encode the certificate end date")?,
    })
}

fn self_signed_root(key: &RsaPrivateKey, validity: Validity) -> Result<String> {
    let signer = SigningKey::<Sha256>::new(key.clone());
    let mut builder = CertificateBuilder::new(
        Profile::Manual { issuer: None },
        SerialNumber::from(0u64),
        validity,
        Name::default(),
        SubjectPublicKeyInfo::from_key(RsaPublicKey::from(key))
            .context("Unable to encode the root public key")?,
        &signer,
    )
    .context("Unable to build the root certificate")?;

    builder
        .add_extension(&BasicConstraints {
            ca: true,
            path_len_constraint: None,
        })
        .context("Unable to add the root certificate constraints")?;

    builder
        .build()
        .context("Unable to sign the root certificate")?
        .to_pem(LineEnding::LF)
        .context("Unable to encode the root certificate")
}

fn leaf_certificate(
    subject_key: &RsaPublicKey,
    root_key: &RsaPrivateKey,
    issuer: Option<Name>,
    validity: Validity,
    root_name: &Name,
    subject_key_identifier: Option<SubjectKeyIdentifier>,
) -> Result<String> {
    let signer = SigningKey::<Sha256>::new(root_key.clone());
    let mut builder = CertificateBuilder::new(
        Profile::Manual { issuer },
        SerialNumber::from(0u64),
        validity,
        root_name.clone(),
        SubjectPublicKeyInfo::from_key(subject_key.clone())
            .context("Unable to encode a leaf public key")?,
        &signer,
    )
    .context("Unable to build a leaf certificate")?;

    builder
        .add_extension(&BasicConstraints {
            ca: false,
            path_len_constraint: None,
        })
        .context("Unable to add the leaf certificate constraints")?;
    builder
        .add_extension(&KeyUsage(
            KeyUsages::DigitalSignature | KeyUsages::KeyEncipherment,
        ))
        .context("Unable to add the leaf key usage")?;
    if let Some(subject_key_identifier) = subject_key_identifier {
        builder
            .add_extension(&subject_key_identifier)
            .context("Unable to add the device key identifier")?;
    }

    builder
        .build()
        .context("Unable to sign a leaf certificate")?
        .to_pem(LineEnding::LF)
        .context("Unable to encode a leaf certificate")
}

/// A fresh uppercase UUIDv4, as iOS expects for `HostID`.
fn new_host_id() -> String {
    uuid::Uuid::new_v4().to_string().to_uppercase()
}

/// Build the `Pair` request. Only public material goes on the wire.
fn pair_request(host_id: &str, system_buid: &str, certificates: &Certificates) -> Value {
    let mut record = Dictionary::new();
    record.insert(
        "DeviceCertificate".to_owned(),
        Value::Data(certificates.device_certificate.as_bytes().to_vec()),
    );
    record.insert(
        "HostCertificate".to_owned(),
        Value::Data(certificates.host_certificate.as_bytes().to_vec()),
    );
    record.insert("HostID".to_owned(), Value::String(host_id.to_owned()));
    record.insert(
        "RootCertificate".to_owned(),
        Value::Data(certificates.root_certificate.as_bytes().to_vec()),
    );
    record.insert(
        "SystemBUID".to_owned(),
        Value::String(system_buid.to_owned()),
    );

    let mut pairing_options = Dictionary::new();
    pairing_options.insert("ExtendedPairingErrors".to_owned(), Value::Boolean(true));

    let mut request = Dictionary::new();
    request.insert("Label".to_owned(), Value::String(LABEL.to_owned()));
    request.insert("PairRecord".to_owned(), Value::Dictionary(record));
    request.insert(
        "PairingOptions".to_owned(),
        Value::Dictionary(pairing_options),
    );
    request.insert("ProtocolVersion".to_owned(), Value::String("2".to_owned()));
    request.insert("Request".to_owned(), Value::String("Pair".to_owned()));
    Value::Dictionary(request)
}

/// Send `Pair` and wait for the user to accept the Trust dialog.
///
/// iOS answers `PairingDialogResponsePending` until the dialog is answered.
/// The retry must happen on the same connection: reopening lockdown would
/// invalidate the pending request and end in `InvalidPairRecord`.
async fn exchange_pair(socket: &mut Box<dyn ReadWrite>, request: &Value) -> Result<Dictionary> {
    let deadline = Instant::now() + PAIR_TIMEOUT;

    loop {
        let response = send_request(socket, request).await?;

        if let Some(error) = response.get("Error").and_then(lockdown_error) {
            match error.as_str() {
                "PairingDialogResponsePending" => {
                    if Instant::now() >= deadline {
                        bail!(
                            "Timed out waiting for the iPhone. Unlock it, tap Trust, and try \
                             again."
                        );
                    }
                    tokio::time::sleep(PAIR_POLL_INTERVAL).await;
                    continue;
                }
                "UserDeniedPairing" => bail!(
                    "The iPhone did not trust this computer. Try again and tap Trust when the \
                     prompt appears."
                ),
                "PasswordProtected" => {
                    bail!("Unlock the iPhone, then try again so it can show the Trust prompt.")
                }
                other => bail!(
                    "Pairing with the iPhone failed. Unlock it and tap Trust when the prompt \
                     appears. ({other})"
                ),
            }
        }

        if response
            .get("Result")
            .and_then(Value::as_string)
            .is_some_and(|result| result == "Failure")
        {
            bail!("The iPhone refused to pair with this computer");
        }

        return Ok(response);
    }
}

/// Read one value from the unencrypted lockdown session.
async fn get_value(socket: &mut Box<dyn ReadWrite>, key: &str) -> Result<Value> {
    let mut request = Dictionary::new();
    request.insert("Label".to_owned(), Value::String(LABEL.to_owned()));
    request.insert("Request".to_owned(), Value::String("GetValue".to_owned()));
    request.insert("Key".to_owned(), Value::String(key.to_owned()));

    let response = self::send_request(socket, &Value::Dictionary(request)).await?;
    if let Some(error) = response.get("Error").and_then(lockdown_error) {
        bail!("The iPhone refused to read {key}: {error}");
    }

    response
        .get("Value")
        .cloned()
        .ok_or_else(|| anyhow!("The iPhone did not return {key}"))
}

async fn send_request(socket: &mut Box<dyn ReadWrite>, value: &Value) -> Result<Dictionary> {
    let mut payload = Vec::new();
    value
        .to_writer_xml(&mut payload)
        .context("Unable to encode a request for the iPhone")?;
    let length = u32::try_from(payload.len())
        .context("The pairing request is too large to send to the iPhone")?;

    socket
        .write_all(&length.to_be_bytes())
        .await
        .context("The connection to the iPhone was lost")?;
    socket
        .write_all(&payload)
        .await
        .context("The connection to the iPhone was lost")?;
    socket
        .flush()
        .await
        .context("The connection to the iPhone was lost")?;

    let mut header = [0u8; 4];
    socket
        .read_exact(&mut header)
        .await
        .context("The iPhone stopped responding while pairing")?;
    let length = u32::from_be_bytes(header) as usize;
    if length > 16 * 1024 * 1024 {
        bail!("The iPhone sent an unexpectedly large pairing response");
    }

    let mut payload = vec![0u8; length];
    socket
        .read_exact(&mut payload)
        .await
        .context("The iPhone stopped responding while pairing")?;

    plist::from_bytes(&payload).context("The iPhone sent a response iUtil could not read")
}

fn lockdown_error(value: &Value) -> Option<String> {
    value
        .as_string()
        .map(str::to_owned)
        .or_else(|| value.as_unsigned_integer().map(|code| code.to_string()))
}

fn local_pairing_file(
    udid: &str,
    host_id: String,
    system_buid: String,
    certificates: Certificates,
    escrow_bag: Option<Vec<u8>>,
    wifi_mac_address: String,
) -> Result<idevice::pairing_file::PairingFile> {
    let mut record = Dictionary::new();
    record.insert(
        "DeviceCertificate".to_owned(),
        Value::Data(certificates.device_certificate.into_bytes()),
    );
    record.insert(
        "HostCertificate".to_owned(),
        Value::Data(certificates.host_certificate.into_bytes()),
    );
    record.insert("HostID".to_owned(), Value::String(host_id));
    record.insert(
        "HostPrivateKey".to_owned(),
        Value::Data(certificates.host_private_key),
    );
    record.insert(
        "RootCertificate".to_owned(),
        Value::Data(certificates.root_certificate.into_bytes()),
    );
    record.insert(
        "RootPrivateKey".to_owned(),
        Value::Data(certificates.root_private_key),
    );
    record.insert("SystemBUID".to_owned(), Value::String(system_buid));
    record.insert("WiFiMACAddress".to_owned(), Value::String(wifi_mac_address));
    record.insert("UDID".to_owned(), Value::String(udid.to_owned()));
    if let Some(escrow_bag) = escrow_bag {
        record.insert("EscrowBag".to_owned(), Value::Data(escrow_bag));
    }

    idevice::pairing_file::PairingFile::from_value(&Value::Dictionary(record))
        .context("Unable to prepare the new pairing record")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::{pkcs1::EncodeRsaPublicKey, pkcs8::AssociatedOid};
    use x509_cert::{
        Certificate,
        der::{Decode, DecodePem},
        ext::pkix::KeyUsages,
    };

    fn test_certificates() -> Certificates {
        let device_key = RsaPrivateKey::new(&mut OsRng, 2048).expect("device key");
        let pem = RsaPublicKey::from(&device_key)
            .to_pkcs1_pem(LineEnding::LF)
            .expect("device public key");
        Certificates::generate(pem.as_bytes()).expect("certificates")
    }

    #[test]
    fn pair_request_contains_only_public_material() {
        let certificates = test_certificates();
        let request = pair_request(
            "11111111-2222-4333-8444-555555555555",
            "AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE",
            &certificates,
        );
        let request = request.as_dictionary().expect("request dictionary");

        assert!(!request.contains_key("HostName"));
        assert_eq!(request["Request"].as_string(), Some("Pair"));
        assert_eq!(request["ProtocolVersion"].as_string(), Some("2"));
        let pairing_options = request["PairingOptions"]
            .as_dictionary()
            .expect("pairing options");
        assert!(
            pairing_options["ExtendedPairingErrors"]
                .as_boolean()
                .unwrap()
        );

        let record = request["PairRecord"].as_dictionary().expect("pair record");
        let mut keys: Vec<_> = record.keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                "DeviceCertificate",
                "HostCertificate",
                "HostID",
                "RootCertificate",
                "SystemBUID",
            ]
        );
        assert!(record["DeviceCertificate"].as_data().is_some());
        assert!(record["HostCertificate"].as_data().is_some());
        assert!(record["RootCertificate"].as_data().is_some());
        assert_eq!(
            record["HostID"].as_string(),
            Some("11111111-2222-4333-8444-555555555555")
        );
    }

    #[test]
    fn host_id_is_an_uppercase_uuid() {
        let host_id = new_host_id();
        assert_eq!(host_id, host_id.to_uppercase());
        assert_eq!(host_id.len(), 36);
        assert_eq!(host_id.as_bytes()[14], b'4');
    }

    #[test]
    fn certificate_chain_has_the_expected_shape() {
        let certificates = test_certificates();
        let root = Certificate::from_pem(certificates.root_certificate.as_bytes())
            .expect("root certificate");
        let host = Certificate::from_pem(certificates.host_certificate.as_bytes())
            .expect("host certificate");
        let device = Certificate::from_pem(certificates.device_certificate.as_bytes())
            .expect("device certificate");

        assert_eq!(root.tbs_certificate.subject, root.tbs_certificate.issuer);
        assert_eq!(host.tbs_certificate.issuer, root.tbs_certificate.subject);
        assert_eq!(device.tbs_certificate.issuer, root.tbs_certificate.subject);

        // libimobiledevice uses serial 0 on all three certificates.
        assert_eq!(root.tbs_certificate.serial_number.as_bytes(), &[0]);
        assert_eq!(host.tbs_certificate.serial_number.as_bytes(), &[0]);
        assert_eq!(device.tbs_certificate.serial_number.as_bytes(), &[0]);

        let root_extensions = root.tbs_certificate.extensions.as_deref().unwrap_or(&[]);
        assert!(root_extensions.iter().any(|extension| {
            extension.extn_id == BasicConstraints::OID
                && extension.extn_value.as_bytes() == [0x30, 0x03, 0x01, 0x01, 0xff]
        }));
        assert!(
            !root_extensions
                .iter()
                .any(|extension| extension.extn_id == KeyUsage::OID)
        );

        let host_extensions = host.tbs_certificate.extensions.as_deref().unwrap_or(&[]);
        assert!(host_extensions.iter().any(|extension| {
            extension.extn_id == BasicConstraints::OID
                && extension.extn_value.as_bytes() == [0x30, 0x00]
        }));
        let host_usage = host_extensions
            .iter()
            .find(|extension| extension.extn_id == KeyUsage::OID)
            .expect("host key usage");
        let host_usage = KeyUsage::from_der(host_usage.extn_value.as_bytes()).expect("key usage");
        assert!(host_usage.0.contains(KeyUsages::DigitalSignature));
        assert!(host_usage.0.contains(KeyUsages::KeyEncipherment));

        let device_extensions = device.tbs_certificate.extensions.as_deref().unwrap_or(&[]);
        assert!(
            device_extensions
                .iter()
                .any(|extension| extension.extn_id == SubjectKeyIdentifier::OID)
        );

        // The leaves are signed by the root, not self-signed.
        assert_ne!(
            host.tbs_certificate.subject_public_key_info,
            root.tbs_certificate.subject_public_key_info
        );
        assert_eq!(
            host.tbs_certificate.signature,
            root.tbs_certificate.signature
        );
        assert_eq!(
            device.tbs_certificate.signature,
            root.tbs_certificate.signature
        );

        // SHA-256 with RSA, as libimobiledevice and pymobiledevice3 use.
        let sha256_with_rsa =
            x509_cert::der::oid::ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.11");
        assert_eq!(root.signature_algorithm.oid, sha256_with_rsa);
        assert_eq!(host.signature_algorithm.oid, sha256_with_rsa);
        assert_eq!(device.signature_algorithm.oid, sha256_with_rsa);
        assert_eq!(host.tbs_certificate.signature.oid, sha256_with_rsa);
        assert_eq!(device.tbs_certificate.signature.oid, sha256_with_rsa);
    }

    #[test]
    fn local_record_round_trips_into_a_pairing_file() {
        let certificates = test_certificates();
        let record = local_pairing_file(
            "00008110-001234567890001E",
            "11111111-2222-4333-8444-555555555555".to_owned(),
            "AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE".to_owned(),
            certificates,
            Some(vec![1, 2, 3]),
            "aa:bb:cc:dd:ee:ff".to_owned(),
        )
        .expect("pairing file");

        assert_eq!(record.udid.as_deref(), Some("00008110-001234567890001E"));
        assert_eq!(record.wifi_mac_address, "aa:bb:cc:dd:ee:ff");
        assert_eq!(record.escrow_bag.as_deref(), Some(&[1, 2, 3][..]));
        assert!(
            record
                .host_private_key
                .starts_with(b"-----BEGIN PRIVATE KEY-----")
        );
    }

    async fn read_frame<R>(reader: &mut R) -> Value
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        let mut header = [0u8; 4];
        reader.read_exact(&mut header).await.expect("read length");
        let mut payload = vec![0u8; u32::from_be_bytes(header) as usize];
        reader.read_exact(&mut payload).await.expect("read payload");
        plist::from_bytes(&payload).expect("response plist")
    }

    async fn write_frame<W>(writer: &mut W, value: &Value)
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        let mut payload = Vec::new();
        value.to_writer_xml(&mut payload).expect("encode response");
        writer
            .write_all(&(payload.len() as u32).to_be_bytes())
            .await
            .expect("write length");
        writer.write_all(&payload).await.expect("write payload");
        writer.flush().await.expect("flush");
    }

    #[tokio::test]
    async fn get_value_uses_lockdown_framing() {
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let request = read_frame(&mut server).await;
            let request = request.as_dictionary().expect("request dictionary");
            assert_eq!(request["Label"].as_string(), Some(LABEL));
            assert_eq!(request["Request"].as_string(), Some("GetValue"));
            assert_eq!(request["Key"].as_string(), Some("DevicePublicKey"));

            let mut response = Dictionary::new();
            response.insert("Value".to_owned(), Value::Data(b"public key".to_vec()));
            write_frame(&mut server, &Value::Dictionary(response)).await;
        });

        let mut socket: Box<dyn ReadWrite> = Box::new(client);
        let value = get_value(&mut socket, "DevicePublicKey")
            .await
            .expect("read value");
        assert_eq!(value.as_data(), Some(&b"public key"[..]));
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn pair_retries_while_the_dialog_is_pending() {
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            for attempt in 0..2 {
                let _ = read_frame(&mut server).await;
                let mut response = Dictionary::new();
                if attempt == 0 {
                    response.insert(
                        "Error".to_owned(),
                        Value::String("PairingDialogResponsePending".to_owned()),
                    );
                } else {
                    response.insert("EscrowBag".to_owned(), Value::Data(vec![9, 9]));
                }
                write_frame(&mut server, &Value::Dictionary(response)).await;
            }
        });

        let mut socket: Box<dyn ReadWrite> = Box::new(client);
        let response = exchange_pair(&mut socket, &Value::Dictionary(Dictionary::new()))
            .await
            .expect("pair response");
        assert_eq!(response["EscrowBag"].as_data(), Some(&[9, 9][..]));
        server.await.expect("server task");
    }
}
