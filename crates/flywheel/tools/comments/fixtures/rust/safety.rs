fn runs() {
    // SAFETY: single line
    unsafe { a() };

    // SAFETY: multi line
    // continued here
    // and here
    unsafe { b() };

    // an ordinary note above
    // SAFETY: the run starts here
    unsafe { c() };

    // SAFETY: attribute between
    #[cfg(unix)]
    unsafe { d() };

    // SAFETY: nested in a macro
    assert_eq!(unsafe { e() }, 1);

    // SAFETY: but nothing unsafe follows
    // so every line is disallowed
    let x = 1;

    // SAFETY: let statement
    let v = unsafe { f() };

    // SAFETY: block containing unsafe deeper
    {
        let y = 2;
        unsafe { g() };
    }
}

// SAFETY: impl
unsafe impl Send for Foo {}

// SAFETY: fn item
#[inline]
#[allow(dead_code)]
unsafe fn raw() {}

// SAFETY: a fn that is not unsafe itself but contains an unsafe block
fn wrapper() {
    unsafe { h() };
}

// SAFETY: no unsafe anywhere in the next item
fn clean() {
    let z = 1; // SAFETY: trailing, not at line start
}

fn two() {
    // SAFETY: first
    // SAFETY: second starts a new run
    unsafe { i() };
    // not safety: lower case
    // safety: lower case
}

fn end() {
    // SAFETY: nothing follows
}

fn generics() {
    // SAFETY: generic let
    let x: HashMap<K, V> = unsafe { a() };
    // SAFETY: closure with two parameters
    let g = |a, b| unsafe { b() };
    // SAFETY: turbofish
    foo::<A, B>(unsafe { c() });
}
