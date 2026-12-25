//! Regression tests for resource bounds on user-controlled `exec` results.

use crate::nbexec::Interp;
use crate::parser::Parser;
use alloc::string::String;

fn run(src: &str) -> String {
    let program = Parser::parse_program(src).expect("parse");
    let mut interp = Interp::new();
    let value = interp.run(&program).expect("exec");
    interp.realm().to_display_string(value)
}

/// `@@replace` reads `length` from a user `exec` result; a huge one must not
/// pre-size the captures list from it (a capacity-overflow abort before).
#[test]
fn replace_huge_exec_length_is_a_range_error() {
    assert_eq!(
        run(
            "var r=/x/; r.exec=function(){return {length:Math.pow(2,50),0:'',index:0};};\
             try{'a'.replace(r,'');'no'}catch(e){e instanceof RangeError}"
        ),
        "true"
    );
    // An ordinary custom result still substitutes its captures.
    assert_eq!(
        run(
            "var r=/x/; var done=false; r.exec=function(){if(done)return null;done=true;\
             return {length:3,0:'a',1:'P',2:'Q',index:0};};\
             'abc'.replace(r,'[$2$1]')"
        ),
        "[QP]bc"
    );
}

/// `@@split` pushes one element per capture of a user `exec` result: a
/// `length` past the array-length limit is a RangeError, not tens of GB.
#[test]
fn split_huge_exec_length_is_a_range_error() {
    assert_eq!(
        run(
            "RegExp.prototype.exec=function(){return {length:Math.pow(2,32),index:0};};\
             try{'ab'.split(/b/);'no'}catch(e){e instanceof RangeError}"
        ),
        "true"
    );
    // A small `limit` stops the array before it could grow past the limit.
    assert_eq!(
        run(
            "RegExp.prototype.exec=function(){return {length:Math.pow(2,32),index:0};};\
             'ab'.split(/b/, 2).length"
        ),
        "2"
    );
}
