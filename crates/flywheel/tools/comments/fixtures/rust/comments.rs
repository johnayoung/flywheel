//! module doc
/// plain doc on a function
fn documented() {}

//// four slashes is an ordinary comment
// ordinary line
/* single line block */
/*
 multi
 line
*/
/* outer /* nested */ still comment */
fn trailing() {
    let x = 1; // trailing
    let y = 2; /* trailing block */
}
#[doc = "a doc attribute"]
fn attr() {}
#![doc = "inner doc attribute"]
#[doc(hidden)]
fn hidden() {}
/** block doc */
fn block_doc() {}
fn after() {}
#[cfg_attr(feature = "x", doc = "cfg_attr doc")]
fn cfg_doc() {}
#[cfg_attr(unix, allow(dead_code))]
fn cfg_plain() {}
