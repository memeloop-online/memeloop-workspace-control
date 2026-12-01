use super::move_manifests::Side;
use k8s_openapi::ByteString;
use std::{
    collections::BTreeMap,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
};

const CERT_ERROR: &str = "could not issue short-lived storage move certificates with OpenSSL";

pub(super) type CertificateFiles = BTreeMap<String, ByteString>;

pub(super) async fn issue_move_certs() -> Result<[CertificateFiles; 2], String> {
    tokio::task::spawn_blocking(issue)
        .await
        .map_err(|_| CERT_ERROR.to_owned())?
        .map_err(|_| CERT_ERROR.to_owned())
}

fn issue() -> std::io::Result<[CertificateFiles; 2]> {
    let private = tempfile::Builder::new()
        .prefix("mwc-move-tls-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let path = private.path();
    openssl(
        path,
        &[
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            "-noenc",
            "-days",
            "2",
            "-subj",
            "/CN=MWC Storage Move CA",
            "-keyout",
            "ca.key",
            "-out",
            "ca.crt",
            "-addext",
            "basicConstraints=critical,CA:TRUE,pathlen:0",
            "-addext",
            "keyUsage=critical,keyCertSign",
        ],
    )?;
    let ca = std::fs::read(path.join("ca.crt"))?;
    Ok([
        leaf(path, &ca, Side::Import)?,
        leaf(path, &ca, Side::Export)?,
    ])
}

fn leaf(path: &Path, ca: &[u8], side: Side) -> std::io::Result<CertificateFiles> {
    let name = format!("mwc-storage-move-{}", side.name());
    let key = format!("{}.key", side.name());
    let cert = format!("{}.crt", side.name());
    let serial = match side {
        Side::Import => "1",
        Side::Export => "2",
    };
    let usage = match side {
        Side::Import => "serverAuth",
        Side::Export => "clientAuth",
    };
    std::fs::write(
        path.join("leaf.ext"),
        format!(
            "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage={usage}\nsubjectAltName=DNS:{name}\n"
        ),
    )?;
    openssl(
        path,
        &[
            "req",
            "-new",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            "-noenc",
            "-subj",
            &format!("/CN={name}"),
            "-keyout",
            &key,
            "-out",
            "leaf.csr",
        ],
    )?;
    openssl(
        path,
        &[
            "x509",
            "-req",
            "-in",
            "leaf.csr",
            "-CA",
            "ca.crt",
            "-CAkey",
            "ca.key",
            "-set_serial",
            serial,
            "-days",
            "2",
            "-extfile",
            "leaf.ext",
            "-out",
            &cert,
        ],
    )?;
    Ok(BTreeMap::from([
        ("ca.crt".to_owned(), ByteString(ca.to_vec())),
        (
            "tls.crt".to_owned(),
            ByteString(std::fs::read(path.join(cert))?),
        ),
        (
            "tls.key".to_owned(),
            ByteString(std::fs::read(path.join(key))?),
        ),
    ]))
}

fn openssl(path: &Path, args: &[&str]) -> std::io::Result<()> {
    let status = Command::new("/usr/bin/openssl")
        .current_dir(path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(std::io::Error::other(CERT_ERROR));
    }
    Ok(())
}
