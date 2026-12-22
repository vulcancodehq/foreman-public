//! Pre-generated synthetic test-only RSA-2048 keypair (eliminates `openssl` CLI subprocesses).
//!
//! This keypair is strictly for offline unit/integration tests and is never used for any real
//! GitHub App or production credential.

use std::sync::OnceLock;

use secrecy::SecretString;

/// Synthetic test-only RSA-2048 PKCS#8 private PEM + SPKI public PEM.
pub struct TestRsaKeypair {
    pub private_pem: SecretString,
    pub public_pem: String,
}

const TEST_RSA_PKCS8_B64: &str = concat!(
    "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDXcgDTHnGXXUxq\n",
    "kmF4XeGQEYZg9meeuCwLmykEIHbT0EI84Hs5tjpa/FRLxmxMXqbZ0witf/ChMTG8\n",
    "in7KSceS01zx2OfJU8e/ibeNTJjgBpUDU1OR3T86BM2DqWeAfsRQRHf19DDpFJrl\n",
    "rsNIO84Key/vbxup+zKCXTRVH/48tkWPANA8WubmO+aGGoqbv5Sgx9etorpVW3wh\n",
    "ho9o0CJFQCX2xjlHRPuP2WsA5XCpiUd4bSmkjiEpUef3XHbCJz7R1woGZUctPzRM\n",
    "FEnIOqVjTth/9ID3eYu1lTH3nPwprb2QaPAMKnWo58o8igSAn6nl5FHkt1P7IZsE\n",
    "myGM4IRlAgMBAAECggEAJfPuU0Kkrg6AfLGmvAaFytRbgM9Hd71n/O9rbU+uvyeL\n",
    "05+T9Zm1c/vJecPNpjJyYCL9/1pvcGXzJgybw1T19FaJpA0a3+uDX6mKDTk2IRjn\n",
    "vTs7mJGKJtVbwtrf4dHzEVTOcSSATT8U/msn+ZyXcl87FYnULMCUqER1CJ3nMphy\n",
    "ogKkfnwCg9hVBGp43U8vlln3e+jODWbkMEuvkumqPQDVu+jmvyc1jJfSghhg15nw\n",
    "kkYQmL6pcQ/6yFWTVPACOkMXgz3FL0KxD6Lus2bFMv1kEe4s+Tvf2NDAmdlVR3u5\n",
    "gP3Us+AEFEm916w4tKQ/0hL0xp3Z/XX9b+iWXmoU7QKBgQDzm5v1KXXTUoCn7N2V\n",
    "MIh1Ii726YJRzCh0fm5YEdTM+giFywaXY5KorZb7ps4XYg8MjcEoA285UdmKHPPp\n",
    "L+QxaoB3+5L18D4w4tt3VxH5GCNrdUEUDdirEbj6SfkJtNO60UGHGp0055if6C3G\n",
    "j6G3yH+8L6yxNO/DB2r6A21/WwKBgQDiZ6WMcQ6by7lzk/6Cmy1CAfdo6vgebO25\n",
    "AOp+/kIFV2Olp0+Mx0rjX+lys7iwW3u78Wu/qmfrum9YXoOGLQ1BG4/q7kykdP8O\n",
    "DBzxFEiGHXpXnU+C1W5ioayDAzY0YlYNjUE6NQL57J6GCE0+bqdSzxQ0/kTI+Sa2\n",
    "7f+QmQcXPwKBgH5kh0dtKn/pN21pHRJx6urzQHDFeOMdzQOcMX4qSkHLnK5mR1Y2\n",
    "yHoSDtskkZtaOjqmNcif945C5F6fZQHg4kGtY1hdQ8Os0Wel3H6Pw3h9SKtRW+Ge\n",
    "yYMAn/vkc3zQwGYWeiwx58zyOKMG4PE7xolHUtb92VjcAWYsLBnpu18vAoGBAIU0\n",
    "1CtITX8OoyNEXMc9Q6iFfaqmLKvCDS//QPjM4c1AuGk7gkti6kXTJYgOA8kHWkqe\n",
    "5XVUbmY8P8yvdxTXpue6rrdb044jI/mA2Ppio7T83QF1ldV1e8feNaCzoA28GcNJ\n",
    "a6oyjHi9ZhuYANKNyjanjc0MGS5hoQyaBPZvgsODAoGBAKGcR0glT4eN6MARV9kf\n",
    "PoCqCwuLdlbqkslNNsMca7NzGuguTD8HxCfJ304Ua+4ObnUXqmcblq6bPiR5ysuK\n",
    "9GjkLjdHmjFSUk9Yy724QwMgQpXqLQ6Te6wmjHri3udiS7fLjU4qge3hL3XPStaE\n",
    "EJV2fkP9sRPIb3WjB47LFI1X\n"
);

const TEST_RSA_SPKI_B64: &str = concat!(
    "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA13IA0x5xl11MapJheF3h\n",
    "kBGGYPZnnrgsC5spBCB209BCPOB7ObY6WvxUS8ZsTF6m2dMIrX/woTExvIp+yknH\n",
    "ktNc8djnyVPHv4m3jUyY4AaVA1NTkd0/OgTNg6lngH7EUER39fQw6RSa5a7DSDvO\n",
    "Cnsv728bqfsygl00VR/+PLZFjwDQPFrm5jvmhhqKm7+UoMfXraK6VVt8IYaPaNAi\n",
    "RUAl9sY5R0T7j9lrAOVwqYlHeG0ppI4hKVHn91x2wic+0dcKBmVHLT80TBRJyDql\n",
    "Y07Yf/SA93mLtZUx95z8Ka29kGjwDCp1qOfKPIoEgJ+p5eRR5LdT+yGbBJshjOCE\n",
    "ZQIDAQAB\n"
);

fn wrap_pem(label: &str, body: &str) -> String {
    format!("-----BEGIN {label}-----\n{body}-----END {label}-----\n")
}

/// Returns the cached synthetic test-only RSA-2048 keypair.
pub fn test_rsa_keypair() -> &'static TestRsaKeypair {
    static KEYPAIR: OnceLock<TestRsaKeypair> = OnceLock::new();
    KEYPAIR.get_or_init(|| TestRsaKeypair {
        private_pem: SecretString::from(wrap_pem("PRIVATE KEY", TEST_RSA_PKCS8_B64)),
        public_pem: wrap_pem("PUBLIC KEY", TEST_RSA_SPKI_B64),
    })
}
