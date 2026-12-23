use foreman_ipc::privilege::rundir::{DirOwner, FlatSocketRequest, RundirRequest};
use foreman_protocol::SIDECAR_DIRS;

use super::*;

#[test]
fn only_root_can_request_provisioning() {
    let founder = DirOwner { uid: 501, gid: 20 };
    let lane = RundirRequest::new("/var/run/foreman", "/var/run/foreman/lane", founder).unwrap();
    let no_lane = RundirRequest::without_lane(founder).unwrap();
    let flat = FlatSocketRequest::new(SIDECAR_DIRS.to_vec());
    for (args, request) in [
        (lane.to_args(), HelperRequest::Provision(lane)),
        (no_lane.to_args(), HelperRequest::Provision(no_lane)),
        (flat.to_args(), HelperRequest::RemoveFlatSockets(flat)),
    ] {
        let args = || args.iter().map(OsString::from);
        assert_eq!(authorize(0, args()), Ok(request));
        for euid in [1, 501, u32::MAX] {
            assert!(authorize(euid, args()).is_err(), "{euid}");
        }
    }
    assert!(authorize(0, []).is_err());
}
