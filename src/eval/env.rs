//! Checkpointed variable environment for compile-time evaluation and propagation.

use std::collections::HashMap;

use crate::tir::{GlobalId, LocalId, VarRef};

use super::val::{R, Stop, Val};

pub(super) struct Env {
    pub(super) locals: Vec<Option<Val>>,
    pub(super) dollar: Vec<Val>,
    /// known values of globals (release-mode propagation only, see `track_globals`)
    pub(super) globals: HashMap<GlobalId, Val>,
    /// whether declarations and assignments of globals are tracked in `globals`
    pub(super) track_globals: bool,
    /// open checkpoints, innermost last: the length of `dollar` and the value each variable
    /// had before its first change since
    checkpoints: Vec<(usize, HashMap<VarRef, Option<Val>>)>,
}

/// Changes to an environment, to apply again with `Env::redo`.
pub(super) type Redo = Vec<(VarRef, Option<Val>)>;

impl Env {
    pub(super) fn new(locals: usize) -> Self {
        Env {
            locals: vec![None; locals],
            dollar: vec![],
            globals: HashMap::new(),
            track_globals: false,
            checkpoints: vec![],
        }
    }

    /// Start recording changes, to undo them with `rollback` or keep them with `commit`.
    pub(super) fn checkpoint(&mut self) {
        self.checkpoints.push((self.dollar.len(), HashMap::new()));
    }

    /// Keep the changes since the innermost checkpoint.
    pub(super) fn commit(&mut self) {
        let (_, saved) = self.checkpoints.pop().unwrap();
        if let Some((_, outer)) = self.checkpoints.last_mut() {
            for (r, old) in saved {
                outer.entry(r).or_insert(old);
            }
        }
    }

    /// Undo the changes since the innermost checkpoint.
    pub(super) fn rollback(&mut self) {
        self.undo();
    }

    /// Undo the changes since the innermost checkpoint, returning them.
    pub(super) fn undo(&mut self) -> Redo {
        let (dollar, saved) = self.checkpoints.pop().unwrap();
        self.dollar.truncate(dollar);
        (saved.into_iter())
            .map(|(r, old)| {
                let now = self.raw(r);
                self.put(r, old);
                (r, now)
            })
            .collect()
    }

    /// Apply changes undone by `undo` again.
    pub(super) fn redo(&mut self, changes: Redo) {
        for (r, v) in changes {
            self.write(r, v);
        }
    }

    fn raw(&self, r: VarRef) -> Option<Val> {
        match r {
            VarRef::Local(l) => self.locals.get(l).cloned().flatten(),
            VarRef::Global(g) => self.globals.get(&g).cloned(),
        }
    }

    /// Set a variable without recording the change.
    fn put(&mut self, r: VarRef, v: Option<Val>) {
        match (r, v) {
            (VarRef::Local(l), v) => {
                if l >= self.locals.len() {
                    self.locals.resize(l + 1, None);
                }
                self.locals[l] = v;
            }
            (VarRef::Global(g), Some(v)) => {
                self.globals.insert(g, v);
            }
            (VarRef::Global(g), None) => {
                self.globals.remove(&g);
            }
        }
    }

    /// Note that `r` is about to change.
    fn record(&mut self, r: VarRef) {
        if let Some((_, saved)) = self.checkpoints.last()
            && !saved.contains_key(&r)
        {
            let old = self.raw(r);
            self.checkpoints.last_mut().unwrap().1.insert(r, old);
        }
    }

    /// Set a variable, recording the change.
    fn write(&mut self, r: VarRef, v: Option<Val>) {
        self.record(r);
        self.put(r, v);
    }

    pub(super) fn var(&self, r: VarRef) -> R<Val> {
        self.raw(r).ok_or(Stop::Unknown)
    }

    pub(super) fn slot(&mut self, r: VarRef) -> R<&mut Val> {
        self.record(r);
        match r {
            VarRef::Local(l) => self.locals.get_mut(l).and_then(|x| x.as_mut()),
            VarRef::Global(g) => self.globals.get_mut(&g),
        }
        .ok_or(Stop::Unknown)
    }

    pub(super) fn forget(&mut self, r: VarRef) {
        if self.raw(r).is_some() {
            self.write(r, None);
        }
    }

    pub(super) fn forget_all<'a>(&mut self, vs: impl Iterator<Item = &'a VarRef>) {
        vs.for_each(|v| self.forget(*v));
    }

    pub(super) fn forget_globals(&mut self, pred: impl Fn(GlobalId) -> bool) {
        let gone: Vec<GlobalId> = self.globals.keys().copied().filter(|g| pred(*g)).collect();
        for g in gone {
            self.forget(VarRef::Global(g));
        }
    }

    pub(super) fn get(&self, l: LocalId) -> R<Val> {
        self.var(VarRef::Local(l))
    }

    pub(super) fn set(&mut self, l: LocalId, v: Val) {
        self.write(VarRef::Local(l), Some(v));
    }

    /// Bind a declaration target: globals are only known through `gconst`, unless tracked.
    pub(super) fn declare(&mut self, target: Option<VarRef>, v: Val) -> R<()> {
        match target {
            Some(VarRef::Local(l)) => self.set(l, v),
            Some(VarRef::Global(g)) if self.track_globals => {
                self.write(VarRef::Global(g), Some(v));
            }
            Some(VarRef::Global(_)) => return Err(Stop::Unknown),
            None => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a copy of the environment would hold.
    type Snapshot = (Vec<Option<Val>>, Vec<(GlobalId, Val)>, usize);

    fn snapshot(env: &Env) -> Snapshot {
        let mut globals: Vec<(GlobalId, Val)> =
            env.globals.iter().map(|(g, v)| (*g, v.clone())).collect();
        globals.sort_by_key(|(g, _)| *g);
        // trailing unset locals do not matter: `set` grows the list as needed
        let mut locals = env.locals.clone();
        while locals.last() == Some(&None) {
            locals.pop();
        }
        (locals, globals, env.dollar.len())
    }

    /// Checkpoints behave like copies: `rollback` (and `undo`) restore exactly what a copy made
    /// at the checkpoint would hold, `commit` keeps the changes for the checkpoint outside, and
    /// `redo` brings back what `undo` took away.
    #[test]
    fn checkpoints_match_copies() {
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut rand = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for _ in 0..200 {
            let mut env = Env::new(4);
            env.track_globals = true;
            // copies made at the open checkpoints, innermost last
            let mut copies: Vec<Snapshot> = Vec::new();
            for _ in 0..300 {
                let var = match rand(2) {
                    0 => VarRef::Local(rand(8) as usize),
                    _ => VarRef::Global(rand(4) as usize),
                };
                let val = Val::Int(rand(1000) as i64);
                match rand(12) {
                    0..=2 => env.declare(Some(var), val).unwrap_or(()),
                    3 => env.forget(var),
                    4 => {
                        if let Ok(slot) = env.slot(var) {
                            *slot = val;
                        }
                    }
                    5 => env.dollar.push(val),
                    6 | 7 => {
                        copies.push(snapshot(&env));
                        env.checkpoint();
                    }
                    8 if !copies.is_empty() => {
                        env.rollback();
                        assert_eq!(snapshot(&env), copies.pop().unwrap());
                    }
                    9 if !copies.is_empty() => {
                        let kept = snapshot(&env);
                        env.commit();
                        copies.pop();
                        assert_eq!(snapshot(&env), kept);
                    }
                    10 if !copies.is_empty() => {
                        // undo, then put the changes back inside the same checkpoint
                        let after = snapshot(&env);
                        let changes = env.undo();
                        let before = copies.last().unwrap().clone();
                        assert_eq!(snapshot(&env), before);
                        env.checkpoint();
                        env.redo(changes);
                        let again = snapshot(&env);
                        assert_eq!((again.0, again.1), (after.0, after.1));
                    }
                    _ => {}
                }
            }
            // leaving every checkpoint by rolling back ends where the first copy was made
            while let Some(copy) = copies.pop() {
                env.rollback();
                assert_eq!(snapshot(&env), copy);
            }
        }
    }
}
