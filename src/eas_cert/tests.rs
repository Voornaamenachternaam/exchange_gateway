//! Tests for EAS `ValidateCert` chain validation ([MS-ASCMD] §2.2.1.22).
//!
//! The X.509 fixtures below were generated with OpenSSL and embedded so the
//! tests exercise real DER parsing, signature verification and trust-anchor
//! matching (not a mock):
//! - `ROOT`      self-signed CA (the trust anchor)
//! - `INT`       intermediate CA signed by ROOT
//! - `LEAF`      emailProtection leaf signed by INT, valid 2026-12-13..2027-12-13
//! - `EXPIRED`   emailProtection leaf signed by INT, valid 2020-01-01..2021-01-01
//! - `UNTRUSTED` self-signed CA that is NOT in the trust store

use super::*;
use base64::Engine;
use rustls_pki_types::CertificateDer;

const ROOT_B64: &str = "MIIDTTCCAjWgAwIBAgIUb2EEmqKT7EUxNLkiy17yTxPBOKIwDQYJKoZIhvcNAQELBQAwLjEdMBsGA1UEAwwUR2F0ZXdheSBUZXN0IFJvb3QgQ0ExDTALBgNVBAoMBFRlc3QwHhcNMjYxMjEzMjE1MTIwWhcNMzYxMjEwMjE1MTIwWjAuMR0wGwYDVQQDDBRHYXRld2F5IFRlc3QgUm9vdCBDQTENMAsGA1UECgwEVGVzdDCCASIwDQYJKoZIhvcNAQEBBQADggEPADCCAQoCggEBAK6WxxZW6z8VP0Binv8vppMsd4UgM2XnsR3zayrMLeuj7PQ2TpeoLbLZbbMfFdrM4UzN/ZfHjLDgTojspSMvtdO7jQOBE8K+qofyKu/3DGaGsB0378PFybw8zDjP7qP7FgFofqijxJsGHUgChO7TSlprW/tMF5qdsUUrfmbGHS0tO2H45TXLdr0wp/ssBH+W8ThSx9KYQVuShv+afOh6DC14MdKZuqAS0epe8Z6qalvt5x6c18eV/tzNoKziQimFXZKnMdZgG3/zpoq73Gf+NjgI9EPMMWwqzAl5GJ2hQCbxL/a8UOn/Qd8JRwfDSJWoA+qs4Bzqygi6orRNlgjbA9MCAwEAAaNjMGEwHQYDVR0OBBYEFNx0XqqT3oWswwqYGaBOZIjAlrDSMB8GA1UdIwQYMBaAFNx0XqqT3oWswwqYGaBOZIjAlrDSMA8GA1UdEwEB/wQFMAMBAf8wDgYDVR0PAQH/BAQDAgEGMA0GCSqGSIb3DQEBCwUAA4IBAQClZmYhLMmpnDoVR2diJQO0QiGP7Hu0XffYVCMw5zyg7BoYymTzrCm5ZnZMrNkuobcb4ld8LOK52HR/Z3L4nJQdnrojQdIN/QiVfuEIvem4JWxVlrWg19VlNr9Q8Wjp0Ix1mpY7ttzwj7pEPdHu2D9K710/m1JOtNYZQYPKnwmFPqdEIroRzce6q526DA8/WiZQXA/IRVo5GVtqqRNS8qzMCuN8Uc7fQpLxOslviV17zpnusXQVxbALX/md48rVM27WwAqxIzTUBLhK8i9I/6IkdFluX8SckaLDmxPtqkBd+bp0NVZSCqnai9MfiSEMtURLXykCOK/1B/+MdN6xT2+F";

const INT_B64: &str = "MIIDWDCCAkCgAwIBAgIUamAv7vvXCpx0o4hTsREs5Zuz74wwDQYJKoZIhvcNAQELBQAwLjEdMBsGA1UEAwwUR2F0ZXdheSBUZXN0IFJvb3QgQ0ExDTALBgNVBAoMBFRlc3QwHhcNMjYxMjEzMjE1MTIwWhcNMzUwMzAxMjE1MTIwWjA2MSUwIwYDVQQDDBxHYXRld2F5IFRlc3QgSW50ZXJtZWRpYXRlIENBMQ0wCwYDVQQKDARUZXN0MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAt5gr3ugDA7dqi4hkQSot67h7TsFmrEhSPdKAhOomRraxVH/2v+cWoxjdFu8WpODIyiqtYHGcsqcVKx0rZgErcgEg6Jy+oP+5zPUHfzIqxYWG+mQ+GW1SlKzjz15Iw8xO6sdEfId/vhcUFrB21ji0TTwwk7960FZkPPYP4bQgdExW8+QKFKvUCMytwAfaSX/LqmtsU0BBLd1ApSl7ym8C2T7b6v79Mcztf4ByOFaf/2082Y/3+ElINoycz2plC+Nq2jv1Qzg3jF8wa5Oej0DVGM382osR96BRiKVCdBq3w13gOXGebMxs9O73H+60jzq7a9fWX0VpAfKPqmYx2gX3YQIDAQABo2YwZDASBgNVHRMBAf8ECDAGAQH/AgEAMA4GA1UdDwEB/wQEAwIBBjAdBgNVHQ4EFgQUnDZ2oyczVpvVFqRCvTBypq9ghA4wHwYDVR0jBBgwFoAU3HReqpPehazDCpgZoE5kiMCWsNIwDQYJKoZIhvcNAQELBQADggEBAADYmp5fINQu3v1NKSfoEAHNcUuppyoi6+2VAO3dfgCkRZyYUWSYTXGn5Hlix0evfrinWW9kYjou9WX18CZ+trUc+7NrQLGWycMG10uypw+O6lmtaRbJr4cyCI1Ma23RfQSF6Nzze3Iic2EarZWwQlgX/x6NWPpd7Ky1m56nxytMIVKuPAi1XeDZassURTDuRoRNVYe5Rpzkaa4o75V/aoiAshhipqbNPTDrYYLJ5SavgpT5Hxlx9ZSxYl3AhRnUfdNvh0yLlaLR9x2dhYr4emyHAr1JbFRmWxM+R9RhjUKj79PmN3ciI6ogBHlgRAqDic+alQftw1CpLVuA7GwhVsg=";

const LEAF_B64: &str = "MIIDmjCCAoKgAwIBAgIUTNSJSyz7If4JCzLQu+n1/A27UtcwDQYJKoZIhvcNAQELBQAwNjElMCMGA1UEAwwcR2F0ZXdheSBUZXN0IEludGVybWVkaWF0ZSBDQTENMAsGA1UECgwEVGVzdDAeFw0yNjEyMTMyMTUxMjBaFw0yNzEyMTMyMTUxMjBaMEExDjAMBgNVBAMMBUFsaWNlMQ0wCwYDVQQKDARUZXN0MSAwHgYJKoZIhvcNAQkBFhFhbGljZUBleGFtcGxlLmNvbTCCASIwDQYJKoZIhvcNAQEBBQADggEPADCCAQoCggEBAKospfWv0QOYIuFH4ygwQbCllI6714kt1ILobkjNjKhZl2NIlMFtrYLgUfMtbwSr5mDa2f7jTVnka8j2ZeASsQff/pb15/lJmwGTxZ5FBDcqmGCjJLNqYAqWigY/5TxvCNefrF8Qi8z7iel/bWF7KRsAKD6g+zmqqiz+DhtCdxSxWZT4PIDaRubuzMnqcf6KugBJ91touJaGGJd8zV9HLgA7tad7bPuT2KvAKExVp1CU2P5uA9iPkNVCztO9Wjygd4Mle22aBhG6/OzoDEr+xhll/WTAjr8VDAUrKoh4LS0MSTtKhfm7/u4etkIJyFEKNdIqpLWKiObeEbpQ0IFMYtsCAwEAAaOBlDCBkTAMBgNVHRMBAf8EAjAAMA4GA1UdDwEB/wQEAwIFoDATBgNVHSUEDDAKBggrBgEFBQcDBDAcBgNVHREEFTATgRFhbGljZUBleGFtcGxlLmNvbTAdBgNVHQ4EFgQU5JQmxCtLkUKdkZRlrXaQYz+riAQwHwYDVR0jBBgwFoAUnDZ2oyczVpvVFqRCvTBypq9ghA4wDQYJKoZIhvcNAQELBQADggEBAAj3USkLGSUQU3lLhaANL6y8mFVsdjaIVvjLOo1dZoBGBfFBnMG2oJT7zpH578wR8nhLb0TPrQW+DHEn8eruBTNqnLUx2iSTHrKBqD4+1L43HvtbC+zFHlLY3lC90tXIAw0qrtSBSEEOVd3ZR1YPVCFuQxfOBBeq4efUEo5iwAUswBCrkfswtqoUS11qt8EEKfTJ9d2lYnkX6knh+X65mZNocEnkjV4mx5cYn37OHMzLoN4gvN5D0HdEt0rfHH6siKt8UOnlMsdiO1eucoW9Xhi9tRJH2qSYfNGm7PjhN7Y+UFiUOHMAFjlvIHsCamFSr21ymX0xV50nxx9nAFawWtc=";

const EXPIRED_B64: &str = "MIIDljCCAn6gAwIBAgIUTNSJSyz7If4JCzLQu+n1/A27UtgwDQYJKoZIhvcNAQELBQAwNjElMCMGA1UEAwwcR2F0ZXdheSBUZXN0IEludGVybWVkaWF0ZSBDQTENMAsGA1UECgwEVGVzdDAeFw0yMDAxMDEwMDAwMDBaFw0yMTAxMDEwMDAwMDBaMD0xDDAKBgNVBAMMA0JvYjENMAsGA1UECgwEVGVzdDEeMBwGCSqGSIb3DQEJARYPYm9iQGV4YW1wbGUuY29tMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA0AepTpd9EV4f/hEHnAgpxjbfqmz2ZjwtTuzPj0pWt0NA8XfLOS/TNbkUNAiWcWyMEPy2CR+mmu0U35zzZovA9p5/e/69ABH3XQJRmqRPn3Yt4LPDCQT63LOOlbQPXy4l41xo/Q79d2kVVGZwXEZTAw6Zh3Wjurw+pTj/Lsm7p32fCNDHTSwbokAk0DGGeYAT7MqWtGtOXoNtL8noixr7of5c1JV9Fu+T+sx4sNIUTSjmvo5fBCMQCwfGhRw0OQrQRyn0emnMR8Ad8zeGWkVk4aZWUqs3dgsgoaKJegBeJCWSw6NM50EHKecuwmDlelPpesHC/Iels6dELXLv+hN56wIDAQABo4GUMIGRMAwGA1UdEwEB/wQCMAAwDgYDVR0PAQH/BAQDAgWgMBMGA1UdJQQMMAoGCCsGAQUFBwMEMBwGA1UdEQQVMBOBEWFsaWNlQGV4YW1wbGUuY29tMB0GA1UdDgQWBBT4hn9KBpEmS6kVR4lbV6vbuYy1ZDAfBgNVHSMEGDAWgBScNnajJzNWm9UWpEK9MHKmr2CEDjANBgkqhkiG9w0BAQsFAAOCAQEALKeAlCO0wJF+2NQy5CM5hTPkRNKIuepp8U0/hLIieLhOrFAWtToEZUIp7R9nt0jZprgScCMoYNupAR+d5N2vZreKxNvwwMKQHl4N5wKtDvcf+5nVeuPDhnQ2+UzluphFKTMvPfAHIDHFWV/teGvfzICNtutcx0JfR/1uT0TyWwXDRgWAhGCRVVGWiZFIFjqtOD7aaWgr8r2w5PJuhcCSMZxFgxy+JxmyCSdY3MsMsf4spyGCqLmzcSi+zeGsqvjTr6gOvMNEDMRDDqxwQr+z8ESUg9rJgrJSH5ahOfTVBjf4Attsbn/Qv60uc0KymMm66lRWrQOEmR/0WaAcubw+oQ==";

const UNTRUSTED_B64: &str = "MIIDNzCCAh+gAwIBAgIUTmqYF9+FZHPZn0xHjdpjLpznZX0wDQYJKoZIhvcNAQELBQAwIzERMA8GA1UEAwwIUm9ndWUgQ0ExDjAMBgNVBAoMBVJvZ3VlMB4XDTI2MTIxMzIxNTEyMFoXDTM2MTIxMDIxNTEyMFowIzERMA8GA1UEAwwIUm9ndWUgQ0ExDjAMBgNVBAoMBVJvZ3VlMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA0aVZQV+1suIOTXTNpNOYcLNyvioh43ZQZzPbv4ZHh1cxfCvNV6q6toet0T9NUlkWodr/xpOoho2ug7HGVtQcVqqhKsFHUzAbv/H0RKSEtxLHAAZkkpgrKsZboVecSaK21Rd7Frpbu7jP6Hjgom6NKdKJYva2n/ge6W/87B4Emc5N+kHPgFaDglKr1mrFu9QhgnDzj2E5QpgDWSnGTQWNNNCO/e7mcP0iOJ1nY1mbGmtV4fWUWZbH43XwCYnvZY52Md+eCD1TQMb3q8gXk1SnhGyz4OGN5fLl+CVSc1V0urlYsjFsR85QST0JHskEQvoqotzewfzyBKKf17pSllutBQIDAQABo2MwYTAdBgNVHQ4EFgQUiTv9akoxIvvSJ2zU7xcayjM9e20wHwYDVR0jBBgwFoAUiTv9akoxIvvSJ2zU7xcayjM9e20wDwYDVR0TAQH/BAUwAwEB/zAOBgNVHQ8BAf8EBAMCAQYwDQYJKoZIhvcNAQELBQADggEBAGWLyYqxZKdP6EIJ1w0tc4eJUpEH9kAt519OGXjU0Lin1vmCfLxozXkQF8H/e4fZGuWaUnId4ksNAEHvs3pynWHL6tG+1S6OK9LQ2jzCG0EJT8y4sfpkr5mMRPw/s14HPnd0/4svts+1/FrNyHmLbCtm4NDocXdG83DBBVnE7ZAskNaToqbxihfaTBT5wgp/h4Ta/8yYWRC9FVie5GauJmWU1aZ6ScRui7PPKx+eoDf9KOmkOHrmoG020JG1EBKWuAfscXr6ZivAQs5jaRUzueiMo87QbZw7ZKLF1AKTN9Gcf4xIYZm7ttna7DOyLanB5RvVvq4d5rSGmvE9C9q84Mg=";

/// A self-signed CA (KeyUsage = keyCertSign|cRLSign) used only to chain
/// [`NOSIGN_LEAF_B64`], whose KeyUsage is `keyEncipherment` only.
const NOSIGN_CA_B64: &str = "MIIDOTCCAiGgAwIBAgIUbR72h0QbfV/EVJvnqhg2ZX9VE8kwDQYJKoZIhvcNAQELBQAwJDETMBEGA1UEAwwKS1UgVGVzdCBDQTENMAsGA1UECgwEVGVzdDAeFw0yNjEyMTQxNjM0NDZaFw0zNjEyMTExNjM0NDZaMCQxEzARBgNVBAMMCktVIFRlc3QgQ0ExDTALBgNVBAoMBFRlc3QwggEiMA0GCSqGSIb3DQEBAQUAA4IBDwAwggEKAoIBAQDP42meJeeaMhBzk+8yyIzhRjFcLf6O3jdNX57LxJ//EklmPDzZRrkl69FvncsQlZbAhEQ6QYVI9WrOvYrrXGX1qLW/GX8KgML/mJInJ/77lBc+JAhuy9COvIyJDbTfk89E/XZQQwrDsUNizsyFu1G0zrKpMkJH4LPu+ORUJtK4fhB+qw0jEGgg2/DO5pjRJvhjf3O11zxO9IRSEqeeXucvxluk0avrbXQYRFscb3pp0rOWw9my8OZjCb/FkYUKDZ3dEj8Anz3fEfbt3gLfEHBGn7MSudUCBcwgQ9RyoeVMsInUBZO6YOZnGePTskimSPMK1lm9yriKkFLqZqwRreo7AgMBAAGjYzBhMB0GA1UdDgQWBBTR1p8c1jDWxpFDcoW6mH2m+XflQTAfBgNVHSMEGDAWgBTR1p8c1jDWxpFDcoW6mH2m+XflQTAPBgNVHRMBAf8EBTADAQH/MA4GA1UdDwEB/wQEAwIBBjANBgkqhkiG9w0BAQsFAAOCAQEAhEKWGQXU5z96f8l5yB65TRSQiIRZHpPRmKnWRxhcplafWz0AagpUWnbhyXY6RBc8WaAvxvE387YU2WdjAJ+io9k81fjIhPYH103rNWinq4S6Q8RdGYGtUgBRYkFCIq2PAzVF+cZWvmIX6lVo/cX45kCG/uysSArZOZFZghK9hIuTtEjh4XfrlGRUTKk8TEzWT6kb5fO/cL0bbhkInZtb5I3NsADQjQ9g42BlA/dxNQrtCUKC9ORR93glGWY3nyC8jY2UiS63Idq2AfxIz8ucaN3NC210GCcuLvnQ8vATzJmRN2Rtmd4ho7xk/fhXMbEzowfjUMrbBIeezNtPheOUGA==";

/// emailProtection leaf whose KeyUsage is `keyEncipherment` ONLY (no
/// digitalSignature / nonRepudiation), so it is not valid for S/MIME signing.
const NOSIGN_LEAF_B64: &str = "MIIDizCCAnOgAwIBAgIUEaCVNhJwr4IXh61y7HQhYyKdSOUwDQYJKoZIhvcNAQELBQAwJDETMBEGA1UEAwwKS1UgVGVzdCBDQTENMAsGA1UECgwEVGVzdDAeFw0yNjEyMTQxNjM0NDZaFw0yODEyMTMxNjM0NDZaMEMxDzANBgNVBAMMBk5vU2lnbjENMAsGA1UECgwEVGVzdDEhMB8GCSqGSIb3DQEJARYSbm9zaWduQGV4YW1wbGUuY29tMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAsy3RycuVYTHkbcmkFPwUozcqg5BKXg+4V15UJ7cAT9yYVpMFYyAQ58CJEJrWS5sZaMcwDHPDNZPZnlRAToMqrp9bIddx4i3n+8SeqqsuVuWdeNw+vmysHQODtFctyBuy9oWWjGvRgeyK1Hzy2VCmZqmebA6H0f9Zh2wimCFwql9MZy8SyKnrW5Y8lIvN9KG0g1p5fS16xmEJzjpROy4kDKgKmfh8TPkz11YQPSYKZ7hSjEcXLL/YD/bScfPGZPm8gqxjnGufhJfysXahUrPX1u1KWffbAlZ0gPZtXHuue3zBEzSyXhJl7CsnSpbUePm1o/HwicHSB4DjzT6WiMtlCwIDAQABo4GVMIGSMAwGA1UdEwEB/wQCMAAwDgYDVR0PAQH/BAQDAgUgMBMGA1UdJQQMMAoGCCsGAQUFBwMEMB0GA1UdEQQWMBSBEm5vc2lnbkBleGFtcGxlLmNvbTAdBgNVHQ4EFgQUJqE4U/P4FzNmm6ePXmsyvjT5A7AwHwYDVR0jBBgwFoAU0dafHNYw1saRQ3KFuph9pvl35UEwDQYJKoZIhvcNAQELBQADggEBAM1Gv1MnXoPxM/QNxI5HYcl/cIlj2PsFtfZhGBdJbcb2GlzfvZBFWU82TKJS/iW0VPVYDNGNEEjLz40jycRKtE3mU9fSl3G/Eq7vW+NQ/NkTmdcwGTQkpyxuyufBL1XBPki4lo6aTYRzFoOTMNilOE7d4P4GtGCe1HuBRGS2ewNw6CC0sPuAp4faol2ra0att3U+SYfBiXPEg1JDHgP4IelhS7Fc7T492nJCXghnQ6xGB/yD3StRgXo5hck8HkSa5fhGdQ9QUmfREZwqqOEQm4Cw2+6c7OGnJe4GqAVFJ7bEs19/AQucILGzyymEq2kPxPPEEqG7bi3spWJz5FH1F4U=";

/// A trust root for the "intermediate KeyUsage forbids keyCertSign" fixtures.
const BADKU_ROOT_B64: &str = "MIIDOTCCAiGgAwIBAgIUPT90kECJB4bCxFLPt8hGNC/zN+cwDQYJKoZIhvcNAQELBQAwJDETMBEGA1UEAwwKS1UgUm9vdCBDQTENMAsGA1UECgwEVGVzdDAeFw0yNjEyMTUyMDMzNDNaFw0zNjEyMTIyMDMzNDNaMCQxEzARBgNVBAMMCktVIFJvb3QgQ0ExDTALBgNVBAoMBFRlc3QwggEiMA0GCSqGSIb3DQEBAQUAA4IBDwAwggEKAoIBAQCGqJM6BM/0TURNPF1O8xc1s/i9P8WZT7SJI4pqwFNygqV6ToEQ6CUEnOYIEZqmoK/Tm/lG7r4lPR2R0zpm2OWSJ1yRT1tAE5GOtYJXse/u+5wsvCQH6WLwMxQfS9XnQCYY8I3dg15huMxX0lMMDthyzaHB108K71SQ5/ZhfazdQvTmcGWWJeRynMSzdCDXKr6hlXM41ECZyz1koH2OgIkvyze0GyHPiSvZjFZr9JqDrh06eBOtyj+oKzw2w7pcAu2iC72nUTSaKD5YfqvjuJqzqv68wUYU3iORU0cwAXkR8n9cOzvyda7NdYqaeQCYgOj6kJtcZHvQ4/H/ted/PjgZAgMBAAGjYzBhMB0GA1UdDgQWBBQxMgHBpb8q0Hwa+8wg/jwqJMnnsDAfBgNVHSMEGDAWgBQxMgHBpb8q0Hwa+8wg/jwqJMnnsDAPBgNVHRMBAf8EBTADAQH/MA4GA1UdDwEB/wQEAwIBBjANBgkqhkiG9w0BAQsFAAOCAQEAWibd8yeD0eHH1Fanc2M4B4TmSEhY7VgySoN457HsUW56laPrhkrZUOjh5fEn1JUdSnvgqc0CP0y9sMwskS1Skay7wxJk6Fd2Fpb57RdCi1cfUW6OG3CPABLDjORdo1E2opoExDnE3b1j72vU0jcNPjNCMHkiyVnQaTpgKROVcKY2Y0M8unKDHAcf2l0SXUKy2vBK8yg2ozmEP7R3F4GQ5J83EjwuE2dCaUVHsWq5OWVtrs0Q1cTPnkDDmuZplzxlf02EoDGDbB6YZYzT8zFiOwx0zUlMiD9xtIZCw51bcIdEnXU7kYZlNcFLoTLHEsdAwNadLgCbqhnhdcDbYPOuOg==";

/// A CA (BasicConstraints cA=TRUE) whose KeyUsage is `digitalSignature` ONLY,
/// i.e. it does NOT permit `keyCertSign`. webpki (which ignores KeyUsage) would
/// accept it as a signer; the gateway must reject a path that relies on it.
const BADKU_INT_B64: &str = "MIIDRTCCAi2gAwIBAgIUb1c4utqBXfyS+rryhpen6RVdt38wDQYJKoZIhvcNAQELBQAwJDETMBEGA1UEAwwKS1UgUm9vdCBDQTENMAsGA1UECgwEVGVzdDAeFw0yNjEyMTUyMDMzNDNaFw0zNjEyMTIyMDMzNDNaMDAxHzAdBgNVBAMMFkJhZCBLVSBJbnRlcm1lZGlhdGUgQ0ExDTALBgNVBAoMBFRlc3QwggEiMA0GCSqGSIb3DQEBAQUAA4IBDwAwggEKAoIBAQDaMz6kuBVJt9ANZT/nGWaMdXfbio/EMNyjMw4mhe71sMmFJTYMVRAaaR3uIYHYKS1trffc45L3tYlNCq6lCSOiTf1Rzl/qhW1hxEOwFSj+jUrCjX3+4a6sm7g9RUSaah4rng8uyoUdEDEdEiMZtOk5JgCnaklAwjM0E3+UvWxE3h2D/L9Jg5NfXMERO2ZvrO8td/Jo/2luWol6bx9AwXLk5WFHfQbdOxr3xlup+SGnv49GEt/tD1EOI7lXq8EFM4PWPCvxbn2V5sm7UDJ6jl1E1Vp8H347dpb3afZQzx5S1fFTCjBhyEAtHDw9Y5QZeDM1LD6XjUD6/eRmeFOCing1AgMBAAGjYzBhMA8GA1UdEwEB/wQFMAMBAf8wDgYDVR0PAQH/BAQDAgeAMB0GA1UdDgQWBBTH6D14aUFcyKTREbliGBNire0TeTAfBgNVHSMEGDAWgBQxMgHBpb8q0Hwa+8wg/jwqJMnnsDANBgkqhkiG9w0BAQsFAAOCAQEAAB1tDrVrUcWmKx8qs5Kb9nj8xB4RO0iwHR8/Vd1YgeFvxmU2do9alfWlty8Zg9gCwBouBWx/W3zY3k4v2VNHbvVIpYsJbu6kGSnI2xfgN4VFvsJcawgDPzVCLG0aNR7dzXH40FZMR5fPWY8nPa9ewjcfogKJwi8DgZIZu/cmpZmOXK8+aD55AnaA2zPyAG+1zcR0DVd8A0otBRkM/v/YXx4kKJjwd0x2pOWWJG0y6DlPjAcUykT9+7NcWbQYnw3TNNdRqFyfPIn50f82G2VUHSDj68D6T2pwKASFTVndynbUtx9dt7ptAhO66sgrXu9LETah1xn1zoBiu83tMj5B+A==";

/// emailProtection leaf signed by [`BADKU_INT_B64`] (a valid signing leaf).
const BADKU_LEAF_B64: &str = "MIIDmjCCAoKgAwIBAgIUXuydnvhj0V4FbOoQnqm0zJCE+E0wDQYJKoZIhvcNAQELBQAwMDEfMB0GA1UEAwwWQmFkIEtVIEludGVybWVkaWF0ZSBDQTENMAsGA1UECgwEVGVzdDAeFw0yNjEyMTUyMDMzNDNaFw0zNjEyMTIyMDMzNDNaMEUxEDAOBgNVBAMMB0JhZGxlYWYxDTALBgNVBAoMBFRlc3QxIjAgBgkqhkiG9w0BCQEWE2JhZGxlYWZAZXhhbXBsZS5jb20wggEiMA0GCSqGSIb3DQEBAQUAA4IBDwAwggEKAoIBAQCiiyFkVVyD4HLO+GxhZeIH/9frL8N7TYLGS1O9G1xNwAovYc5yFvhQiluZa4yVjgs4wPcaGctQn3r5mMdKOSlb7LIzT89nCH6JmQG4lSMWkJH/SboVppZu43NRX8yoRQny9E1XuIidhMH/ha1nZEhukBacMlRLAguDfwrmXf8DXNv2Ylmd43eqTpuDSZJtoJ1C5hI5xCrueVJqzSI877pGQ1hGIj3mcijQ06cxAqSRQGIHeTr2nUwUIzA9noEjc2DBOVoVBvjcbxD0wU/zBRY+DAQZqZmma6o6ReZOdGNw0rd8hm50m3tHkvLWetc+hrXTRliCbwXpA+Rp6ZasbGd3AgMBAAGjgZYwgZMwDAYDVR0TAQH/BAIwADAOBgNVHQ8BAf8EBAMCBaAwEwYDVR0lBAwwCgYIKwYBBQUHAwQwHgYDVR0RBBcwFYETYmFkbGVhZkBleGFtcGxlLmNvbTAdBgNVHQ4EFgQUCnfXAduoKnwEwONfADPMGtULXwowHwYDVR0jBBgwFoAUx+g9eGlBXMik0RG5YhgTYq3tE3kwDQYJKoZIhvcNAQELBQADggEBAAfGaF7h9zbBKOqRhi29YFFq87M9QAQG/7bHdeFWrAt/dmqw6gGqKfgAKMNSN0h/DZCuWRkCiD7Z5+oKAVmzitLbpw8nG1R/iw5WLlxRieuWuPqgmwQ7KSBtjNtvwHiXE/vbj2mrguDQvcQE+0CSwokC+jOpjXAgCufvbPnQtM5R/XzfNYn33KbuhpyYb7zNCQBabYI4+eaz1DItq+VTSQwef/LldkpFkxapWIH8mXpBqW8GKwUn/nYI9NVYg4VbF0uHEUQBedrXa58Noqt9rid/FilmoRLNt1XmW40gf8xOsJKDhd7b5UjaOIVQyy172u41xcIKUQpgdS/u0gZeRvQ=";

fn der(b64: &str) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(b64)
        .expect("fixture base64")
}

fn anchor(b64: &str) -> CertificateDer<'static> {
    CertificateDer::from(der(b64))
}

/// Build a `ValidateCert` request body from DER base64 strings.
fn request_xml(certificates: &[&str], chain: &[&str], check_crl: Option<&str>) -> String {
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="utf-8"?><ValidateCert xmlns="ValidateCert:">"#,
    );
    if !chain.is_empty() {
        xml.push_str("<CertificateChain>");
        for c in chain {
            let _ = std::fmt::Write::write_fmt(
                &mut xml,
                format_args!("<Certificate>{c}</Certificate>"),
            );
        }
        xml.push_str("</CertificateChain>");
    }
    xml.push_str("<Certificates>");
    for c in certificates {
        let _ =
            std::fmt::Write::write_fmt(&mut xml, format_args!("<Certificate>{c}</Certificate>"));
    }
    xml.push_str("</Certificates>");
    if let Some(v) = check_crl {
        let _ = std::fmt::Write::write_fmt(&mut xml, format_args!("<CheckCRL>{v}</CheckCRL>"));
    }
    xml.push_str("</ValidateCert>");
    xml
}

/// A FIXED instant inside the fixture certificates' validity windows
/// (2027-06-01T00:00:00Z). Using `UnixTime::now()` made the tests depend on the
/// wall clock: the `LEAF` fixture is valid 2026-12-13..2027-12-13, so the suite
/// would start failing after that date. The `EXPIRED` fixture (2020-2021) is
/// expired at this instant, so the expiry test still exercises a real expired
/// certificate.
fn now() -> UnixTime {
    UnixTime::since_unix_epoch(std::time::Duration::from_secs(1_811_808_000))
}

#[test]
fn valid_chain_to_trusted_root_is_success() {
    let xml = request_xml(&[LEAF_B64], &[INT_B64], None);
    let parsed = parse_request(&xml).expect("request parses");
    let out = validate(&parsed, &[anchor(ROOT_B64)], now());
    assert_eq!(out.global_status, 1, "valid chain must succeed");
    assert_eq!(out.cert_statuses, vec![1]);
}

#[test]
fn expired_certificate_is_status_7() {
    let xml = request_xml(&[EXPIRED_B64], &[INT_B64], None);
    let parsed = parse_request(&xml).expect("request parses");
    let out = validate(&parsed, &[anchor(ROOT_B64)], now());
    assert_eq!(out.global_status, 17);
    assert_eq!(out.cert_statuses, vec![7], "expired cert must be status 7");
}

#[test]
fn untrusted_root_is_status_4() {
    // The chain supplies the intermediate + an untrusted CA, but no path to the
    // configured trust anchor (ROOT).
    let xml = request_xml(&[LEAF_B64], &[INT_B64, UNTRUSTED_B64], None);
    let parsed = parse_request(&xml).expect("request parses");
    let out = validate(&parsed, &[anchor(UNTRUSTED_B64)], now());
    assert_eq!(out.global_status, 17);
    assert_eq!(out.cert_statuses, vec![4]);
}

#[test]
fn self_signed_ca_offered_as_end_entity_is_status_11() {
    // UNTRUSTED is a self-signed CA. Offered as an end-entity certificate it is
    // rejected as CA misuse before any trust decision (it is also untrusted).
    let xml = request_xml(&[UNTRUSTED_B64], &[], None);
    let parsed = parse_request(&xml).expect("request parses");
    let out = validate(&parsed, &[anchor(ROOT_B64)], now());
    assert_eq!(out.cert_statuses, vec![11]);
}

#[test]
fn trust_anchor_used_as_end_entity_is_status_11() {
    let xml = request_xml(&[ROOT_B64], &[], None);
    let parsed = parse_request(&xml).expect("request parses");
    let out = validate(&parsed, &[anchor(ROOT_B64)], now());
    assert_eq!(
        out.cert_statuses,
        vec![11],
        "a CA certificate offered as an end entity is misused"
    );
}

#[test]
fn check_crl_1_reports_revocation_unknown() {
    let xml = request_xml(&[LEAF_B64], &[INT_B64], Some("1"));
    let parsed = parse_request(&xml).expect("request parses");
    assert!(parsed.check_crl);
    let out = validate(&parsed, &[anchor(ROOT_B64)], now());
    assert_eq!(out.global_status, 17);
    assert_eq!(
        out.cert_statuses,
        vec![14],
        "CheckCRL=1 must not report success when revocation cannot be checked"
    );
}

#[test]
fn check_crl_0_ignores_unverifiable_revocation() {
    let xml = request_xml(&[LEAF_B64], &[INT_B64], Some("0"));
    let parsed = parse_request(&xml).expect("request parses");
    assert!(!parsed.check_crl);
    let out = validate(&parsed, &[anchor(ROOT_B64)], now());
    assert_eq!(out.cert_statuses, vec![1]);
}

#[test]
fn missing_certificates_is_protocol_error() {
    let xml = r#"<ValidateCert xmlns="ValidateCert:"><CheckCRL>0</CheckCRL></ValidateCert>"#;
    assert!(parse_request(xml).is_none());
}

#[test]
fn empty_certificates_is_protocol_error() {
    let xml = r#"<ValidateCert xmlns="ValidateCert:"><Certificates></Certificates></ValidateCert>"#;
    assert!(parse_request(xml).is_none());
}

#[test]
fn malformed_base64_certificate_is_status_10() {
    let xml = request_xml(&["not-valid-base64!!"], &[INT_B64], None);
    let parsed = parse_request(&xml).expect("request parses");
    assert_eq!(parsed.certificates.len(), 1);
    assert!(parsed.certificates[0].is_none());
    let out = validate(&parsed, &[anchor(ROOT_B64)], now());
    assert_eq!(out.global_status, 17);
    assert_eq!(
        out.cert_statuses,
        vec![10],
        "a malformed certificate is a format error (status 10), not a chain error"
    );
}

#[test]
fn self_closing_certificate_is_status_10() {
    let xml = r#"<ValidateCert xmlns="ValidateCert:"><Certificates><Certificate/></Certificates></ValidateCert>"#;
    let parsed = parse_request(xml).expect("request parses");
    assert_eq!(parsed.certificates.len(), 1);
    assert!(parsed.certificates[0].is_none());
    let out = validate(&parsed, &[anchor(ROOT_B64)], now());
    assert_eq!(out.cert_statuses, vec![10]);
}

#[test]
fn oversized_certificate_text_is_rejected_before_decode() {
    // More than MAX_CERT_TEXT_BYTES of base64 is rejected as an undecodable
    // certificate rather than being decoded into a large buffer.
    let huge = "A".repeat(MAX_CERT_TEXT_BYTES + 4);
    let xml = request_xml(&[&huge], &[], None);
    let parsed = parse_request(&xml).expect("request parses");
    assert_eq!(parsed.certificates.len(), 1);
    assert!(parsed.certificates[0].is_none());
}

#[test]
fn check_crl_xsd_spelling_is_accepted() {
    let xml = format!(
        r#"<ValidateCert xmlns="ValidateCert:"><Certificates><Certificate>{LEAF_B64}</Certificate></Certificates><CheckCrl>1</CheckCrl></ValidateCert>"#
    );
    let parsed = parse_request(&xml).expect("request parses");
    assert!(
        parsed.check_crl,
        "the XSD spelling CheckCrl must be honored"
    );
}

#[test]
fn empty_anchor_set_reports_untrusted() {
    let xml = request_xml(&[LEAF_B64], &[INT_B64], None);
    let parsed = parse_request(&xml).expect("request parses");
    let out = validate(&parsed, &[], now());
    assert_eq!(out.cert_statuses, vec![4]);
}

#[test]
fn too_many_certificates_is_rejected() {
    let certs: Vec<&str> = std::iter::repeat_n(LEAF_B64, MAX_VALIDATE_CERTIFICATES + 1).collect();
    let xml = request_xml(&certs, &[], None);
    assert!(parse_request(&xml).is_none());
}

#[test]
fn certificate_chain_absent_still_parses() {
    let xml = request_xml(&[LEAF_B64], &[], None);
    let parsed = parse_request(&xml).expect("request parses");
    assert!(parsed.chain.is_empty());
    assert_eq!(parsed.certificates.len(), 1);
}

#[test]
fn render_response_shape_and_wbxml_roundtrip() {
    let outcome = ValidateCertOutcome {
        global_status: 17,
        cert_statuses: vec![1, 7],
    };
    let xml = render_response(&outcome);
    assert!(xml.contains("<Status>17</Status>"));
    assert_eq!(xml.matches("<Certificate><Status>").count(), 2);

    // The response must encode as a WBXML ValidateCert document and decode
    // back with the same statuses (the client only understands WBXML here).
    let wbxml = crate::wbxml::Wbxml::new();
    let encoded = wbxml.encode(&xml).expect("WBXML encode");
    let decoded = wbxml.decode(&encoded).expect("WBXML decode");
    assert!(decoded.contains("<Status>17</Status>"));
    assert!(decoded.contains("<Status>7</Status>"));
}

#[test]
fn pem_bundle_parses_every_certificate() {
    let pem = format!(
        "-----BEGIN CERTIFICATE-----\n{ROOT_B64}\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\n{INT_B64}\n-----END CERTIFICATE-----\n"
    );
    let anchors = parse_pem_certificates(pem.as_bytes()).expect("valid bundle");
    assert_eq!(anchors.len(), 2);
}

#[test]
fn empty_pem_bundle_yields_no_anchors() {
    // A file with NO certificate block is an intentional "trust nothing"
    // bundle: Ok(empty), distinct from a malformed block (an Err).
    assert!(
        parse_pem_certificates(b"no certificates here")
            .expect("empty bundle is Ok")
            .is_empty()
    );
}

#[test]
fn malformed_pem_block_is_a_load_error() {
    // A configured bundle with a block that cannot be decoded must FAIL the
    // load (Status 17), never silently drop the entry and publish a "complete"
    // set that hides the missing anchor.
    let bad = format!("-----BEGIN CERTIFICATE-----\n{ROOT_B64}\n"); // no END
    assert!(parse_pem_certificates(bad.as_bytes()).is_err());
    let empty_block = "-----BEGIN CERTIFICATE-----\n-----END CERTIFICATE-----\n";
    assert!(parse_pem_certificates(empty_block.as_bytes()).is_err());
    let bad_b64 = "-----BEGIN CERTIFICATE-----\n!!!notbase64!!!\n-----END CERTIFICATE-----\n";
    assert!(parse_pem_certificates(bad_b64.as_bytes()).is_err());
    // A non-UTF-8 (e.g. DER) file is a misconfigured PEM path: Err.
    assert!(parse_pem_certificates(&[0xff, 0xfe, 0x00]).is_err());
}

#[test]
fn intermediate_without_key_cert_sign_is_invalid_purpose() {
    // The intermediate is cA=TRUE but its KeyUsage is digitalSignature only (no
    // keyCertSign). webpki ignores KeyUsage and would accept it as a signer; the
    // gateway must reject a path that relies on it as Status 9 (a chain
    // certificate used for what it is not valid for, §2.2.3.177.18).
    let xml = request_xml(&[BADKU_LEAF_B64], &[BADKU_INT_B64], None);
    let parsed = parse_request(&xml).expect("request parses");
    let out = validate(&parsed, &[anchor(BADKU_ROOT_B64)], now());
    assert_eq!(
        out.cert_statuses,
        vec![9],
        "an intermediate whose KeyUsage forbids keyCertSign is Status 9"
    );
}

#[test]
fn intermediate_with_key_cert_sign_still_succeeds() {
    // Control: the normal INT fixture permits keyCertSign, so the re-verification
    // excludes nothing and the leaf is a plain success.
    let xml = request_xml(&[LEAF_B64], &[INT_B64], None);
    let parsed = parse_request(&xml).expect("request parses");
    let out = validate(&parsed, &[anchor(ROOT_B64)], now());
    assert_eq!(out.cert_statuses, vec![1]);
}

#[test]
fn duplicate_certificate_containers_are_protocol_errors() {
    let dup_certificates = format!(
        r#"<ValidateCert xmlns="ValidateCert:"><Certificates><Certificate>{LEAF_B64}</Certificate></Certificates><Certificates><Certificate>{LEAF_B64}</Certificate></Certificates></ValidateCert>"#
    );
    assert!(parse_request(&dup_certificates).is_none());
    let dup_chain = format!(
        r#"<ValidateCert xmlns="ValidateCert:"><CertificateChain><Certificate>{INT_B64}</Certificate></CertificateChain><CertificateChain><Certificate>{INT_B64}</Certificate></CertificateChain><Certificates><Certificate>{LEAF_B64}</Certificate></Certificates></ValidateCert>"#
    );
    assert!(parse_request(&dup_chain).is_none());
    // A self-closing container counts as the one occurrence, so a following real
    // container is a duplicate.
    let self_closing_then_real = format!(
        r#"<ValidateCert xmlns="ValidateCert:"><Certificates/><Certificates><Certificate>{LEAF_B64}</Certificate></Certificates></ValidateCert>"#
    );
    assert!(parse_request(&self_closing_then_real).is_none());
}

#[test]
fn truncated_check_crl_is_a_protocol_error() {
    // An UNCLOSED element reaches EOF with its capture pending; accepting it
    // would treat a truncated `CheckCRL=1` as "absent" (validating with 0).
    let truncated = format!(
        r#"<ValidateCert xmlns="ValidateCert:"><Certificates><Certificate>{LEAF_B64}</Certificate></Certificates><CheckCRL>1"#
    );
    assert!(parse_request(&truncated).is_none());
    // A truncated document with the root left open is likewise rejected.
    let truncated_root = format!(
        r#"<ValidateCert xmlns="ValidateCert:"><Certificates><Certificate>{LEAF_B64}</Certificate></Certificates>"#
    );
    assert!(parse_request(&truncated_root).is_none());
}

#[test]
fn check_crl_invalid_value_is_protocol_error() {
    let xml = request_xml(&[LEAF_B64], &[INT_B64], Some("2"));
    assert!(parse_request(&xml).is_none());
}

#[tokio::test]
async fn eas_command_dispatches_validate_cert_with_configured_anchors() {
    // A configured bundle makes the trust store deterministic for the test.
    let dir = std::env::temp_dir();
    let path = dir.join(format!("gw-validatecert-{}.pem", std::process::id()));
    let pem = format!("-----BEGIN CERTIFICATE-----\n{ROOT_B64}\n-----END CERTIFICATE-----\n");
    std::fs::write(&path, pem).expect("write PEM");

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        smime_ca_bundle: path.to_string_lossy().into_owned(),
        hmac_secret: secrecy::SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = std::sync::Arc::new(crate::models::AppState::new(
        cfg,
        std::sync::Arc::new(storage),
    ));
    let wbxml = crate::wbxml::Wbxml::new();

    let valid = request_xml(&[LEAF_B64], &[INT_B64], None);
    let resp = crate::eas::handle_validate_cert(&state, &valid, &wbxml, false, "req-valid").await;
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    let text = String::from_utf8(body.to_vec()).expect("utf8");
    assert!(
        text.contains("<Status>1</Status>"),
        "a trusted chain must be acknowledged, got: {text}"
    );

    let expired = request_xml(&[EXPIRED_B64], &[INT_B64], None);
    let resp = crate::eas::handle_validate_cert(&state, &expired, &wbxml, false, "req-exp").await;
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    let text = String::from_utf8(body.to_vec()).expect("utf8");
    assert!(
        text.contains("<Status>17</Status>") && text.contains("<Certificate><Status>7</Status>"),
        "an expired certificate must fail closed with status 7, got: {text}"
    );

    let _ = std::fs::remove_file(&path);
}

/// Drive a real `ValidateCert` request through the EAS front door
/// ([`crate::eas::handle`]) so removing the dispatcher's `ValidateCert` arm
/// (or reverting it to an unconditional success) fails this test. The auth
/// probe is answered by a stub JMAP `/session` endpoint.
#[tokio::test]
async fn validate_cert_reaches_the_handler_through_the_eas_front_door() {
    async fn session() -> axum::response::Response {
        axum::response::Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                serde_json::to_vec(&serde_json::json!({
                    "apiUrl": "http://127.0.0.1:1/",
                    "downloadUrl": "http://127.0.0.1:1/download/{accountId}/{blobId}",
                    "uploadUrl": "http://127.0.0.1:1/upload/{accountId}",
                    "eventSourceUrl": "http://127.0.0.1:1/eventsource",
                    "state": "s",
                    "username": "u",
                    "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                    "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                    "capabilities": {}
                }))
                .expect("session json"),
            ))
            .expect("session response")
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let base = format!(
        "http://127.0.0.1:{}",
        listener.local_addr().expect("addr").port()
    );
    let app = axum::Router::new().route("/session", axum::routing::get(session));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // A configured ROOT bundle lets the EXPIRED fixture chain to a trusted
    // anchor, so the per-certificate verdict is status 7 (expired), not 4.
    let dir = std::env::temp_dir();
    let path = dir.join(format!(
        "gw-validatecert-frontdoor-{}.pem",
        std::process::id()
    ));
    let pem = format!("-----BEGIN CERTIFICATE-----\n{ROOT_B64}\n-----END CERTIFICATE-----\n");
    std::fs::write(&path, pem).expect("write PEM");

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: base,
        caldav_base: String::new(),
        email_enabled: false,
        mail_domain: "example.com".to_string(),
        smime_ca_bundle: path.to_string_lossy().into_owned(),
        hmac_secret: secrecy::SecretString::from("a".repeat(32)),
        auth_probe_min_interval_ms: 0,
        ..Default::default()
    };
    let state = std::sync::Arc::new(crate::models::AppState::new(
        cfg,
        std::sync::Arc::new(storage),
    ));

    // The front door always WBXML-decodes the request body.
    let xml = request_xml(&[EXPIRED_B64], &[INT_B64], None);
    let body = crate::wbxml::Wbxml::new()
        .encode(&xml)
        .expect("encode ValidateCert request");

    let auth = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("user@example.com:pw")
    );
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::AUTHORIZATION,
        axum::http::HeaderValue::from_str(&auth).expect("auth header"),
    );
    headers.insert(
        "x-forwarded-proto",
        axum::http::HeaderValue::from_static("https"),
    );
    headers.insert(
        "MS-ASProtocolVersion",
        axum::http::HeaderValue::from_static("16.1"),
    );
    let mut query = std::collections::HashMap::new();
    query.insert("Cmd".to_string(), "ValidateCert".to_string());

    let resp = crate::eas::handle(
        axum::extract::State(state),
        axum::http::Method::POST,
        axum::extract::Query(query),
        headers,
        axum::body::Bytes::from(body),
    )
    .await;
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("response body");
    let text = crate::wbxml::Wbxml::new()
        .decode(&bytes)
        .expect("decode WBXML response");
    assert!(
        text.contains("<Certificate><Status>7</Status>"),
        "the front door must dispatch ValidateCert and report the expired certificate as \
         status 7, got: {text}"
    );

    let _ = std::fs::remove_file(&path);
}

#[test]
fn char_reference_in_check_crl_is_parsed() {
    // quick-xml 0.42 emits `Event::GeneralRef` for `&#49;`; it must resolve to
    // "1" (CheckCRL on), not be silently dropped (which would read as CheckCRL
    // absent and report a revoked-but-unchecked chain as success).
    let xml = format!(
        r#"<ValidateCert xmlns="ValidateCert:"><Certificates><Certificate>{LEAF_B64}</Certificate></Certificates><CertificateChain><Certificate>{INT_B64}</Certificate></CertificateChain><CheckCRL>&#49;</CheckCRL></ValidateCert>"#
    );
    let parsed = parse_request(&xml).expect("request parses");
    assert!(parsed.check_crl, "&#49; must decode to CheckCRL=1");
    // With CheckCRL on and no revocation source, a valid chain is status 14.
    let out = validate(&parsed, &[anchor(ROOT_B64)], now());
    assert_eq!(out.cert_statuses, vec![14]);
}

#[test]
fn key_usage_without_signing_bits_is_status_6() {
    // A leaf with emailProtection EKU but KeyUsage = keyEncipherment only is
    // NOT valid for signing. rustls-webpki ignores the KeyUsage BIT STRING, so
    // the gateway checks it explicitly ([MS-ASCMD] §2.2.3.177.18 status 6).
    let xml = format!(
        r#"<ValidateCert xmlns="ValidateCert:"><Certificates><Certificate>{NOSIGN_LEAF_B64}</Certificate></Certificates></ValidateCert>"#
    );
    let parsed = parse_request(&xml).expect("request parses");
    let out = validate(&parsed, &[anchor(NOSIGN_CA_B64)], now());
    assert_eq!(out.global_status, 17);
    assert_eq!(
        out.cert_statuses,
        vec![6],
        "a certificate whose KeyUsage forbids signing must be status 6"
    );

    // Sanity: the leaf with a Digital Signature KeyUsage is not rejected by the
    // KeyUsage check (it succeeds against its own anchor).
    let xml = format!(
        r#"<ValidateCert xmlns="ValidateCert:"><Certificates><Certificate>{LEAF_B64}</Certificate></Certificates><CertificateChain><Certificate>{INT_B64}</Certificate></CertificateChain></ValidateCert>"#
    );
    let parsed = parse_request(&xml).expect("request parses");
    let out = validate(&parsed, &[anchor(ROOT_B64)], now());
    assert_eq!(out.cert_statuses, vec![1]);
}

#[test]
fn key_usage_helper_reads_the_bit_string() {
    // The CA fixtures have KeyUsage = keyCertSign|cRLSign (no signing bits); the
    // leaf fixtures have digitalSignature.
    assert_eq!(
        key_usage_verdict(&der(ROOT_B64)),
        KeyUsageVerdict::Forbidden
    );
    assert_eq!(key_usage_verdict(&der(INT_B64)), KeyUsageVerdict::Forbidden);
    assert_eq!(key_usage_verdict(&der(LEAF_B64)), KeyUsageVerdict::Allowed);
    assert_eq!(
        key_usage_verdict(&der(EXPIRED_B64)),
        KeyUsageVerdict::Allowed
    );
    assert_eq!(
        key_usage_verdict(&der(NOSIGN_LEAF_B64)),
        KeyUsageVerdict::Forbidden
    );
}

#[test]
fn malformed_key_usage_value_is_rejected_not_treated_as_absent() {
    // A decodable KeyUsage BIT STRING with digitalSignature (bit 0): allowed.
    assert_eq!(
        classify_key_usage(&[0x03, 0x02, 0x07, 0x80]),
        KeyUsageVerdict::Allowed
    );
    // keyCertSign only (bit 5): decodable but no signing bit → forbidden.
    assert_eq!(
        classify_key_usage(&[0x03, 0x02, 0x02, 0x04]),
        KeyUsageVerdict::Forbidden
    );
    // A value that is not a BIT STRING (here an OCTET STRING) cannot be
    // decoded: FAIL CLOSED (Malformed), never silently "allowed" like an
    // absent KeyUsage.
    assert_eq!(
        classify_key_usage(&[0x04, 0x01, 0x00]),
        KeyUsageVerdict::Malformed
    );
    // A truncated BIT STRING (length says 5, one byte present) is malformed.
    assert_eq!(
        classify_key_usage(&[0x03, 0x05, 0x07, 0x80]),
        KeyUsageVerdict::Malformed
    );
}

#[test]
fn failed_os_trust_store_load_is_retryable_not_cached_empty() {
    // An empty store WITH load errors is a transient failure → Err, so the
    // cache retries after its backoff instead of permanently caching an empty
    // anchor set (which would distrust every chain even after recovery).
    assert!(
        resolve_native_anchors(Vec::new(), 2).is_err(),
        "an errored empty OS load must be retryable"
    );
    // A genuinely empty store (no errors) is "trust nothing".
    let empty = resolve_native_anchors(Vec::new(), 0).expect("empty store is Ok");
    assert!(empty.is_empty());
    // A partially-loaded store (some errors, some certs) is used as-is.
    let loaded = resolve_native_anchors(vec![anchor(LEAF_B64)], 3).expect("partial load is Ok");
    assert_eq!(loaded.len(), 1);
}

#[test]
fn certificate_list_accepts_exactly_the_cap_and_rejects_one_past() {
    // MAX_VALIDATE_CERTIFICATES is the per-request ceiling; at the cap the
    // request parses (each entry reported), one past is a protocol error.
    let at_cap = (0..MAX_VALIDATE_CERTIFICATES)
        .map(|_| format!("<Certificate>{LEAF_B64}</Certificate>"))
        .collect::<String>();
    let xml = format!(
        r#"<ValidateCert xmlns="ValidateCert:"><Certificates>{at_cap}</Certificates></ValidateCert>"#
    );
    let parsed = parse_request(&xml).expect("at the cap the request parses");
    assert_eq!(parsed.certificates.len(), MAX_VALIDATE_CERTIFICATES);

    let over = format!("{at_cap}<Certificate>{LEAF_B64}</Certificate>");
    let xml = format!(
        r#"<ValidateCert xmlns="ValidateCert:"><Certificates>{over}</Certificates></ValidateCert>"#
    );
    assert!(
        parse_request(&xml).is_none(),
        "one past the cap is rejected"
    );
}

#[test]
fn der_size_cap_is_enforced_at_the_boundary() {
    // MAX_CERT_BYTES bounds the DECODED DER. At exactly the cap the value is
    // accepted; one byte past is rejected (the observable is Some/None, not a
    // crash). (The text-level cap has its own test,
    // `oversized_certificate_text_is_rejected_before_decode`.)
    let at_cap = base64::engine::general_purpose::STANDARD.encode(vec![0u8; MAX_CERT_BYTES]);
    assert!(super::decode_cert_base64(&at_cap).is_some());
    let over = base64::engine::general_purpose::STANDARD.encode(vec![0u8; MAX_CERT_BYTES + 1]);
    assert!(super::decode_cert_base64(&over).is_none());
}

#[test]
fn check_crl_leading_zero_denotes_true() {
    // xs:integer: "01" == 1 (leading zeros are a valid lexical form).
    let xml = request_xml(&[LEAF_B64], &[INT_B64], Some("01"));
    let parsed = parse_request(&xml).expect("request parses");
    assert!(parsed.check_crl);
    let out = validate(&parsed, &[anchor(ROOT_B64)], now());
    assert_eq!(out.cert_statuses, vec![14]);
}

#[test]
fn check_crl_plus_one_and_negative_zero() {
    assert!(
        parse_request(&request_xml(&[LEAF_B64], &[INT_B64], Some("+1")))
            .expect("request parses")
            .check_crl
    );
    assert!(
        !parse_request(&request_xml(&[LEAF_B64], &[INT_B64], Some("-0")))
            .expect("request parses")
            .check_crl
    );
}

#[test]
fn check_crl_empty_is_protocol_error() {
    // A present but empty element has no xs:integer lexical form.
    let xml = format!(
        r#"<ValidateCert xmlns="ValidateCert:"><Certificates><Certificate>{LEAF_B64}</Certificate></Certificates><CheckCRL></CheckCRL></ValidateCert>"#
    );
    assert!(parse_request(&xml).is_none());
}

#[test]
fn check_crl_self_closing_is_protocol_error() {
    let xml = format!(
        r#"<ValidateCert xmlns="ValidateCert:"><Certificates><Certificate>{LEAF_B64}</Certificate></Certificates><CheckCRL/></ValidateCert>"#
    );
    assert!(parse_request(&xml).is_none());
}

#[test]
fn check_crl_boolean_literal_is_protocol_error() {
    // "true" is a boolean, not the declared integer type.
    let xml = request_xml(&[LEAF_B64], &[INT_B64], Some("true"));
    assert!(parse_request(&xml).is_none());
}

#[test]
fn certificate_outside_container_is_protocol_error() {
    let xml = format!(
        r#"<ValidateCert xmlns="ValidateCert:"><Certificate>{LEAF_B64}</Certificate></ValidateCert>"#
    );
    assert!(parse_request(&xml).is_none());
}

#[test]
fn nested_certificate_is_protocol_error() {
    let xml = format!(
        r#"<ValidateCert xmlns="ValidateCert:"><Certificates><Unexpected><Certificate>{LEAF_B64}</Certificate></Unexpected></Certificates></ValidateCert>"#
    );
    assert!(parse_request(&xml).is_none());
}

#[test]
fn check_crl_outside_root_is_protocol_error() {
    let xml = format!(
        r#"<ValidateCert xmlns="ValidateCert:"><Certificates><CheckCRL>1</CheckCRL><Certificate>{LEAF_B64}</Certificate></Certificates></ValidateCert>"#
    );
    assert!(parse_request(&xml).is_none());
}

#[test]
fn check_crl_split_by_a_comment_is_not_silently_joined() {
    // The XML text content of `0 <!--c-->1` is `0 1` (an invalid xs:integer);
    // per-event trimming must not turn it into `01` and accept it.
    let xml = format!(
        r#"<ValidateCert xmlns="ValidateCert:"><Certificates><Certificate>{LEAF_B64}</Certificate></Certificates><CheckCRL>0 <!--c-->1</CheckCRL></ValidateCert>"#
    );
    assert!(
        parse_request(&xml).is_none(),
        "`0 1` across a comment is not a valid integer"
    );
}

#[test]
fn check_crl_whitespace_around_the_value_is_trimmed_once() {
    // Trimming the assembled value keeps a valid padded integer valid.
    let xml = format!(
        r#"<ValidateCert xmlns="ValidateCert:"><Certificates><Certificate>{LEAF_B64}</Certificate></Certificates><CheckCRL> 1 </CheckCRL></ValidateCert>"#
    );
    assert!(parse_request(&xml).expect("request parses").check_crl);
}

#[test]
fn duplicate_check_crl_is_protocol_error() {
    // [MS-ASCMD] §2.2.3.26 permits at most one CheckCRL; a second (even the
    // other spelling) must be rejected, never silently replace the first (which
    // could downgrade `1` to `0` and skip revocation).
    let xml = format!(
        r#"<ValidateCert xmlns="ValidateCert:"><Certificates><Certificate>{LEAF_B64}</Certificate></Certificates><CheckCRL>1</CheckCRL><CheckCrl>0</CheckCrl></ValidateCert>"#
    );
    assert!(
        parse_request(&xml).is_none(),
        "duplicate CheckCRL must be a protocol error"
    );
}

#[test]
fn unparseable_leaf_fails_closed() {
    // DER that x509-cert cannot parse: the KeyUsage cannot be read, so the
    // verdict must be Malformed (fail closed), never Allowed.
    assert_eq!(
        key_usage_verdict(&[0xde, 0xad, 0xbe, 0xef]),
        KeyUsageVerdict::Malformed
    );
}

#[test]
fn whitespace_only_bundle_path_is_not_the_os_store() {
    // A whitespace-only path must be attempted as a file (and fail), not
    // silently treated as "unset" → OS roots.
    assert!(load_trust_anchors("   ").is_err());
}
