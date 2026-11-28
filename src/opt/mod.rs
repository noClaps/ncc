//! Release-mode optimisations on the typed IR, after folding (`eval`).
//!
//! The C compiler is not relied on to optimise further: everything that can be decided from
//! NC's own semantics is done here, so the C that is written out is already optimised.
//!
//! - `inline`: every call of a non-recursive function is replaced by its body;
//! - `eval::Evaluator::refold`: folding and constant propagation again, over the inlined code;
//! - `simplify`: copy propagation, and flattening the blocks inlining leaves behind;
//! - `checks`: range analysis, dropping overflow, conversion and bounds checks that cannot fail;
//! - `dce`: dead code elimination, so that nothing unused is bound or hoisted;
//! - `cse`: common subexpression elimination and loop-invariant code motion, then `simplify`
//!   again for the copies hoisting leaves.
//!
//! Dead code elimination and tree shaking (`dce`, `shake`) run again afterwards. The tests
//! build release output with the C compiler at `-O0`, so what they check is done here.

mod checks;
mod cse;
mod inline;
mod simplify;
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
    if simplify::run(p) {
        crate::eval::Evaluator::refold(p, sm);
    }
    checks::run(p);
    // what is left to bind and hoist, after removing what is never used
    crate::dce::run(p);
    if cse::run(p) {
        simplify::run(p);
    }
}
