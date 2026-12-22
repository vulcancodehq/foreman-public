use nix::unistd::Gid;

use super::*;

#[test]
fn named_user_grants_obey_acl_mask_and_take_precedence_over_other() {
    let lane = LaneIdentity {
        uid: 1001,
        groups: vec![Gid::from_raw(1000)],
    };
    for (user_permissions, mask, requested, expected) in [
        (0o5_u16, 0o5_u16, 0o5, true),
        (0o5, 0o1, 0o5, false),
        (0o5, 0o1, 0o1, true),
        (0, 0o7, 0o1, false),
    ] {
        let mut acl = 2_u32.to_le_bytes().to_vec();
        for (tag, permissions, id) in [
            (ACL_USER_OBJ, 0o7, u32::MAX),
            (ACL_USER, user_permissions, lane.uid),
            (ACL_GROUP_OBJ, 0, u32::MAX),
            (ACL_MASK, mask, u32::MAX),
            (ACL_OTHER, 0o7, u32::MAX),
        ] {
            acl.extend(tag.to_le_bytes());
            acl.extend(permissions.to_le_bytes());
            acl.extend(id.to_le_bytes());
        }
        assert_eq!(
            acl_permits(&acl, 501, 20, &lane, requested).unwrap(),
            expected
        );
    }
}
