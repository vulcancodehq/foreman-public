use foreman_ipc::privilege::rundir::DirOwner;

use super::*;

#[test]
fn only_root_can_request_provisioning() {
    let founder = DirOwner { uid: 501, gid: 20 };
    let request = RundirRequest::new("/var/run/foreman", "/var/run/foreman/lane", founder).unwrap();
    let args = || request.to_args().map(OsString::from);
    assert_eq!(authorize(0, args()), Ok(request.clone()));
    for euid in [1, 501, u32::MAX] {
        assert!(authorize(euid, args()).is_err(), "{euid}");
    }
    assert!(authorize(0, []).is_err());
}
