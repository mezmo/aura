//! Checks the contract's protos against the rules of the spec set that a
//! descriptor can show.

mod buf;
mod lints;
mod protoc;
mod tree;

#[test]
fn the_contract_is_at_revision_1() {
    assert_eq!(
        aura_plugin_proto::v1::REVISION,
        1,
        "Raising the revision means each item it adds says `Since revision N.` in its comment, \
         and the host sends that item only to a plugin whose revision names it (spec/compatibility.md, \
         Revisions). Add those gates, then update this test."
    );
}
