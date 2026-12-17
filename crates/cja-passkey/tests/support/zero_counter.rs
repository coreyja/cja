//! A single synced credential. `SoftPasskey` always increments before signing.
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{
    digest::{SHA256, digest},
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair},
};
use serde_cbor_2::Value::{Bytes, Integer, Map, Text};
use std::collections::BTreeMap;
use uuid::Uuid;
use webauthn_authenticator_rs::{
    AuthenticatorBackendHashedClientData, WebauthnAuthenticator, error::WebauthnCError,
};
use webauthn_rs::prelude::Base64UrlSafeData;
use webauthn_rs_proto::{
    AuthenticationExtensionsClientOutputs, AuthenticatorAssertionResponseRaw,
    AuthenticatorAttestationResponseRaw, PublicKeyCredential, PublicKeyCredentialCreationOptions,
    PublicKeyCredentialRequestOptions, RegisterPublicKeyCredential,
    RegistrationExtensionsClientOutputs,
};

pub struct ZeroCounter {
    key: EcdsaKeyPair,
    id: Uuid,
}

pub fn device() -> WebauthnAuthenticator<ZeroCounter> {
    let rng = SystemRandom::new();
    let alg = &ECDSA_P256_SHA256_ASN1_SIGNING;
    let der = EcdsaKeyPair::generate_pkcs8(alg, &rng).unwrap();
    WebauthnAuthenticator::new(ZeroCounter {
        key: EcdsaKeyPair::from_pkcs8(alg, der.as_ref(), &rng).unwrap(),
        id: Uuid::new_v4(),
    })
}

fn auth_data(rp_id: &str, flags: u8) -> Vec<u8> {
    let mut data = digest(&SHA256, rp_id.as_bytes()).as_ref().to_vec();
    data.push(flags);
    data.extend(0_u32.to_be_bytes());
    data
}

// Present, verified, backup eligible and backed up at both ceremonies.
const FLAGS: u8 = 0x01 | 0x04 | 0x08 | 0x10;

impl AuthenticatorBackendHashedClientData for ZeroCounter {
    fn perform_register(
        &mut self,
        _: Vec<u8>,
        options: PublicKeyCredentialCreationOptions,
        _: u32,
    ) -> Result<RegisterPublicKeyCredential, WebauthnCError> {
        // COSE ES256 key from the uncompressed P-256 point (04 || x || y).
        let point = self.key.public_key().as_ref();
        let cose = Map([
            (Integer(1), Integer(2)),  // EC2
            (Integer(3), Integer(-7)), // ES256
            (Integer(-1), Integer(1)), // P-256
            (Integer(-2), Bytes(point[1..33].to_vec())),
            (Integer(-3), Bytes(point[33..].to_vec())),
        ]
        .into());
        let mut data = auth_data(&options.rp.id, FLAGS | 0x40); // attested credential data
        data.extend([0; 16]); // AAGUID
        data.extend(16_u16.to_be_bytes());
        data.extend(self.id.as_bytes());
        data.extend(serde_cbor_2::to_vec(&cose).unwrap());
        let attestation = Map([
            (Text("fmt".into()), Text("none".into())),
            (Text("attStmt".into()), Map(BTreeMap::new())),
            (Text("authData".into()), Bytes(data)),
        ]
        .into());
        Ok(RegisterPublicKeyCredential {
            id: URL_SAFE_NO_PAD.encode(self.id),
            raw_id: self.id.as_bytes().as_slice().into(),
            type_: "public-key".into(),
            extensions: RegistrationExtensionsClientOutputs::default(),
            response: AuthenticatorAttestationResponseRaw {
                attestation_object: serde_cbor_2::to_vec(&attestation).unwrap().into(),
                client_data_json: Base64UrlSafeData::new(),
                transports: None,
            },
        })
    }

    fn perform_auth(
        &mut self,
        client_data_hash: Vec<u8>,
        options: PublicKeyCredentialRequestOptions,
        _: u32,
    ) -> Result<PublicKeyCredential, WebauthnCError> {
        assert!(options.allow_credentials.is_empty());
        let data = auth_data(&options.rp_id, FLAGS);
        let signed = [data.as_slice(), &client_data_hash].concat();
        let signature = self.key.sign(&SystemRandom::new(), &signed).unwrap();
        Ok(PublicKeyCredential {
            id: URL_SAFE_NO_PAD.encode(self.id),
            raw_id: self.id.as_bytes().as_slice().into(),
            type_: "public-key".into(),
            extensions: AuthenticationExtensionsClientOutputs::default(),
            response: AuthenticatorAssertionResponseRaw {
                authenticator_data: data.into(),
                client_data_json: Base64UrlSafeData::new(),
                signature: signature.as_ref().into(),
                user_handle: None,
            },
        })
    }
}
