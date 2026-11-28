//! Release-mode optimisations on the typed IR, after folding (`eval`).
//!
//! The C compiler is not relied on to optimise further: everything that can be decided from
//! NC's own semantics is done here, so the C that is written out is already optimised.
//!
//! - `inline`: every call of a non-recursive function is replaced by its body;
//! - `eval::Evaluator::refold`: folding and constant propagation again, over the inlined code;
//! - `demote`: globals that only the top-level code uses become locals of `main`;
//! - `sra`: struct and tuple locals built from literals and used only by field become a
//!   local per field;
//! - `simplify`: copy propagation, and flattening the blocks inlining leaves behind;
//! - `forbind`: the element a `for` loop iterates (`for c in g[r]`) is bound to a local
//!   that its body reads instead;
//! - `checks`: range analysis, dropping overflow, conversion and bounds checks that cannot fail;
//! - `dce`: dead code elimination, so that nothing unused is bound or hoisted;
//! - `cse`: common subexpression elimination and loop-invariant code motion, then `simplify`
//!   again for the copies hoisting leaves.
//!
//! Dead code elimination and tree shaking (`dce`, `shake`) run again afterwards. The tests
//! build release output with the C compiler at `-O0`, so what they check is done here.

mod checks;
mod cse;
mod demote;
mod forbind;
mod inline;
mod simplify;
mod sra;
pub(crate) mod util;

use crate::diag::SourceMap;
use crate::tir::Program;

pub fn run(p: &mut Program, sm: &SourceMap) {
    // folding can turn function values into known functions, whose calls are then inlined
    for _ in 0..3 {
        if !inline::run(p) {
            break;
        }
        crate::eval::Evaluator::refold(p, sm);
    }
    // what inlining brought into `main` no longer keeps a global one
    let mut changed = demote::run(p);
    // inlining leaves struct and tuple arguments in locals that are only read by field, once
    // copy propagation has removed the parameter copies
    for _ in 0..4 {
        if !(simplify::run(p) | sra::run(p)) {
            break;
        }
        changed = true;
    }
    if changed {
        crate::eval::Evaluator::refold(p, sm);
    }
    // an element a loop iterates, read again in its body, is read once
    forbind::run(p);
    checks::run(p);
    // what is left to bind and hoist, after removing what is never used
    crate::dce::run(p);
    if cse::run(p) {
        simplify::run(p);
    }
}
