use super::*;

#[test]
fn a_workspace_adds_its_own_head_only_when_the_server_cannot_read_it() {
    let heads = |unseen: &[&str]| {
        let state = HeadsState {
            heads: vec![vec![1; 64], vec![2; 64]],
            version: 1,
            workspace_heads: [("own", 3), ("other", 4)]
                .map(|(name, id)| (name.to_owned(), vec![id; 64]))
                .into(),
            unseen_workspaces: unseen.iter().map(|name| name.to_string()).collect(),
        };
        let heads = heads_for_workspace(state, "own");
        heads.iter().map(|id| id.as_bytes()[0]).collect::<Vec<_>>()
    };
    assert_eq!(heads(&[]), [1, 2]);
    assert_eq!(heads(&["other"]), [1, 2]);
    assert_eq!(heads(&["other", "own"]), [1, 2, 3]);
}
