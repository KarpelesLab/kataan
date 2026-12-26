use super::host_roots::RootScope;
use super::*;
use crate::realm::hidden_layout::HiddenLayout;

impl Interp {
    /// Runs an ES2025 `Iterator.prototype` helper (`map`/`filter`/`take`/`drop`/
    /// `flatMap`/`reduce`/`toArray`/`forEach`/`some`/`every`/`find`) on the
    /// receiver iterator `this_val` (GetIteratorDirect: `this` must be an Object
    /// and is stepped through its `next` method). The lazy helpers
    /// (`map`/`filter`/`take`/`drop`/`flatMap`) return a fresh
    /// `%IteratorHelperPrototype%` object that pulls from the source on demand (so
    /// they are lazy, interleave with direct `.next()`, and work on infinite
    /// iterators); the consuming helpers drive the source to completion (closing it
    /// on early exit / abrupt completion). A non-object `this` is a TypeError.
    pub(crate) fn iterator_proto_helper(
        &mut self,
        method: &str,
        this_val: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        // GetIteratorDirect: `this` must be an Object; its `next` method is read
        // once. (A non-object — including a primitive `this` — is a TypeError.)
        if !self.is_object_value(this_val) {
            return Err(self.type_error(&alloc::format!(
                "Iterator.prototype.{method} requires that 'this' be an Object"
            )));
        }
        let this_h = this_val.as_handle().map(Handle::from_raw).unwrap();
        let needs_fn = matches!(
            method,
            "map" | "filter" | "flatMap" | "reduce" | "forEach" | "some" | "every" | "find"
        );
        let f = args.first().copied().unwrap_or(NanBox::undefined());
        // The lazy helpers validate their argument *before* reading `next` per
        // spec; on failure of the limit/callback coercion they must close `this`.
        match method {
            "map" | "filter" | "flatMap" => {
                if !f
                    .as_handle()
                    .is_some_and(|r| self.is_callable(Handle::from_raw(r)))
                {
                    self.iterator_close(this_h)?;
                    return Err(self.type_error(&alloc::format!(
                        "Iterator.prototype.{method} called with a non-callable argument"
                    )));
                }
                return self.make_iter_helper(method, this_val, Some(f), 0.0);
            }
            "take" | "drop" => {
                // ToNumber(limit). A NaN numLimit is a RangeError; otherwise the
                // *integer* limit (ToIntegerOrInfinity, truncating toward zero) must
                // be >= 0 — so `take(-0.5)` → 0 (allowed), `take(-1)` throws. Close
                // the iterator on any throw.
                let n = match self.coerce_to_number(f) {
                    Ok(n) => self.realm.to_number(n),
                    Err(e) => {
                        let _ = self.iterator_close(this_h);
                        return Err(e);
                    }
                };
                // trunc_toward_zero maps NaN to 0, so check NaN explicitly first.
                let lim = trunc_toward_zero(n);
                if n.is_nan() || lim < 0.0 {
                    let _ = self.iterator_close(this_h);
                    let m = self.new_str(&alloc::format!(
                        "Iterator.prototype.{method} limit must be a non-negative number"
                    ));
                    return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
                }
                return self.make_iter_helper(method, this_val, None, lim);
            }
            _ => {}
        }
        // The consuming helpers require a callable first argument up front.
        if needs_fn
            && !f
                .as_handle()
                .is_some_and(|r| self.is_callable(Handle::from_raw(r)))
        {
            self.iterator_close(this_h)?;
            return Err(self.type_error(&alloc::format!(
                "Iterator.prototype.{method} called with a non-callable argument"
            )));
        }
        // Consuming helpers: pull from `this` lazily via its `next` method, so a
        // user iterator's side effects and closing semantics are observed.
        let next = self.read_member(this_h, "next")?;
        // The receiver, its `next`, the callback and what the helper has
        // gathered are rooted across each step and callback call (see
        // `host_roots`).
        let mut sc = self.root_scope(&[this_val, next, f]);
        sc.hold(args.get(1).copied().unwrap_or(NanBox::undefined()));
        match method {
            "toArray" => {
                let base = sc.held_mark();
                while let Some(v) = sc.step(this_h, next)? {
                    sc.hold(v);
                }
                let out = sc.take_held(base);
                Ok(NanBox::handle(sc.realm.new_array(out).to_raw()))
            }
            "forEach" => {
                let mut i = 0u64;
                while let Some(v) = sc.step(this_h, next)? {
                    let r = sc.call_cb(f, NanBox::undefined(), &[v, NanBox::number(i as f64)]);
                    if let Err(e) = r {
                        let _ = sc.iterator_close(this_h);
                        return Err(e);
                    }
                    i += 1;
                }
                Ok(NanBox::undefined())
            }
            "some" | "every" | "find" => {
                let mut i = 0u64;
                // (`find` returns the value it passed: rooted across the call.)
                let slot = sc.held_mark();
                sc.hold(NanBox::undefined());
                while let Some(v) = sc.step(this_h, next)? {
                    sc.set_held(slot, v);
                    let r = match sc.call_cb(f, NanBox::undefined(), &[v, NanBox::number(i as f64)])
                    {
                        Ok(r) => r,
                        Err(e) => {
                            let _ = sc.iterator_close(this_h);
                            return Err(e);
                        }
                    };
                    let t = sc.realm.truthy(r);
                    match method {
                        "every" if !t => {
                            sc.iterator_close(this_h)?;
                            return Ok(NanBox::boolean(false));
                        }
                        "some" if t => {
                            sc.iterator_close(this_h)?;
                            return Ok(NanBox::boolean(true));
                        }
                        "find" if t => {
                            sc.iterator_close(this_h)?;
                            return Ok(v);
                        }
                        _ => {}
                    }
                    i += 1;
                }
                Ok(match method {
                    "every" => NanBox::boolean(true),
                    "some" => NanBox::boolean(false),
                    _ => NanBox::undefined(),
                })
            }
            // reduce
            _ => {
                let mut acc;
                let mut i = 0u64;
                let slot = sc.held_mark();
                sc.hold(NanBox::undefined());
                if args.len() >= 2 {
                    acc = args[1];
                } else {
                    match sc.step(this_h, next)? {
                        Some(v) => {
                            acc = v;
                            sc.set_held(slot, v);
                            i = 1;
                        }
                        None => {
                            return Err(
                                sc.type_error("Reduce of empty iterator with no initial value")
                            );
                        }
                    }
                }
                while let Some(v) = sc.step(this_h, next)? {
                    let args = [acc, v, NanBox::number(i as f64)];
                    acc = match sc.call_cb(f, NanBox::undefined(), &args) {
                        Ok(a) => {
                            sc.set_held(slot, a);
                            a
                        }
                        Err(e) => {
                            let _ = sc.iterator_close(this_h);
                            return Err(e);
                        }
                    };
                    i += 1;
                }
                Ok(acc)
            }
        }
    }

    /// One step of the iterator protocol on iterator object `it` using its cached
    /// `next` method: returns `Some(value)` for `{done:false}`, `None` once done.
    /// The result must be an object (else a TypeError).
    pub(crate) fn iter_step(
        &mut self,
        it: Handle,
        next: NanBox,
    ) -> Result<Option<NanBox>, ExecError> {
        // A RegExp String Iterator in the learned layout with the built-in
        // `next`: its step's value, with no result object (whose `done` and
        // `value` would be plain own data, read unobservably). (The VM's
        // `IteratorStep` has tried the realm-only steps below already.)
        if let Some(nh) = next.as_handle().map(Handle::from_raw)
            && self.realm.native_at(nh) == Some(N_GEN_ITER_NEXT)
            && let Some([m, s, f]) = self
                .realm
                .rsi_layout
                .as_ref()
                .and_then(|l| l.peek(&self.realm, it))
            && self.get_function_realm(nh) == self.cur_realm
        {
            return self.regexp_string_iter_value(it, m, s, f);
        }
        // A built-in Set/Map/string/snapshot iterator with the built-in
        // `next`: the step needs only the realm, and no result object (as
        // the VM's `IteratorStep` takes it).
        if let Some(step) =
            realm_builtin_iter_step(&mut self.realm, next, NanBox::handle(it.to_raw()))
        {
            return Ok(step);
        }
        // A live array iterator with the built-in `next`: its step without
        // the result object, whose `done` and `value` are plain own data
        // (unobservable reads).
        if let Some(nh) = next.as_handle().map(Handle::from_raw)
            && self.realm.native_at(nh) == Some(N_GEN_ITER_NEXT)
            && self.get_function_realm(nh) == self.cur_realm
            && self.realm.get_property(it, GEN_COLL).is_none()
            && self.realm.get_property(it, GEN_TA).is_none()
            && let Some(arr) = self
                .realm
                .get_property(it, GEN_ARR)
                .and_then(|v| v.as_handle())
                .map(Handle::from_raw)
        {
            return self.live_array_iter_step(it, arr);
        }
        let Some(rh) = self.iter_step_result(it, next)? else {
            return Ok(None);
        };
        Ok(Some(match self.ordinary_own_data(rh, "value") {
            Some(v) => v,
            None => self.read_member(rh, "value")?,
        }))
    }

    /// IteratorStep: calls `next` and reads the result's `done`, returning the
    /// result object while not done — its `value` is left unread (an
    /// iterator helper's `drop` skips values without reading them).
    fn iter_step_result(&mut self, it: Handle, next: NanBox) -> Result<Option<Handle>, ExecError> {
        // The built-in iterators' own `next` (an array/string/collection
        // iterator) is called directly: `call_with_this` would only enter the
        // realm it already runs in and reach this same native by dispatch.
        let res = match next.as_handle().map(Handle::from_raw) {
            Some(nh)
                if self.realm.native_at(nh) == Some(N_GEN_ITER_NEXT)
                    && self.get_function_realm(nh) == self.cur_realm =>
            {
                let saved = core::mem::replace(&mut self.this_val, NanBox::handle(it.to_raw()));
                let r = self.gen_iter_next(NanBox::handle(it.to_raw()));
                self.this_val = saved;
                r?
            }
            _ => self.call_with_this(next, NanBox::handle(it.to_raw()), &[])?,
        };
        self.iter_result_done(res)
    }

    /// `IteratorValue` of an iterator result `res` that is not done (see
    /// [`Self::iter_result_done`]); `None` once done.
    pub(crate) fn iter_result_value(&mut self, res: NanBox) -> Result<Option<NanBox>, ExecError> {
        let Some(rh) = self.iter_result_done(res)? else {
            return Ok(None);
        };
        Ok(Some(match self.ordinary_own_data(rh, "value") {
            Some(v) => v,
            None => self.read_member(rh, "value")?,
        }))
    }

    /// The tail of `IteratorStep`: the iterator result `res` must be an
    /// object; its `done` is read, and the result returned while not done.
    fn iter_result_done(&mut self, res: NanBox) -> Result<Option<Handle>, ExecError> {
        if !self.is_object_value(res) {
            return Err({
                let m = self.realm.iter_result_message(res);
                self.type_error(&m)
            });
        }
        let rh = Handle::from_raw(res.as_handle().unwrap());
        // `done`/`value` of an ordinary result object are plain own data slots
        // (always so for a built-in iterator's fresh result); anything else
        // takes the full `[[Get]]`.
        let done = match self.ordinary_own_data(rh, "done") {
            Some(v) => v,
            None => self.read_member(rh, "done")?,
        };
        if self.realm.truthy(done) {
            return Ok(None);
        }
        Ok(Some(rh))
    }

    /// Builds a lazy `%IteratorHelperPrototype%`-based helper object for `map`,
    /// `filter`, `take`, `drop`, or `flatMap`, capturing the underlying iterator
    /// `source` (its `next` read once via GetIteratorDirect) and the callback /
    /// limit. The helper's `next` (see [`Self::iter_helper_next`]) drives the
    /// transformation on demand.
    fn make_iter_helper(
        &mut self,
        kind: &str,
        source: NanBox,
        f: Option<NanBox>,
        limit: f64,
    ) -> Result<NanBox, ExecError> {
        let src_h = source.as_handle().map(Handle::from_raw).unwrap();
        let next = self.read_member(src_h, "next")?;
        let proto = self.iter_helper_proto();
        let h = self.realm.new_object_with_proto(proto);
        let kind_str = self.new_str(kind);
        self.realm.set_hidden_property(h, HELPER_KIND, kind_str);
        self.realm.set_hidden_property(h, HELPER_SOURCE, source);
        self.realm.set_hidden_property(h, HELPER_NEXT, next);
        if let Some(fv) = f {
            self.realm.set_hidden_property(h, HELPER_FN, fv);
        }
        self.realm
            .set_hidden_property(h, HELPER_LIMIT, NanBox::number(limit));
        self.realm
            .set_hidden_property(h, HELPER_COUNTER, NanBox::number(0.0));
        Ok(NanBox::handle(h.to_raw()))
    }

    /// The eager-generator iterator's `next`: advances the hidden buffer cursor,
    /// surfacing the `return` value once after the yields are exhausted.
    pub(crate) fn gen_iter_next(&mut self, this: NanBox) -> Result<NanBox, ExecError> {
        let Some(h) = this.as_handle().map(Handle::from_raw) else {
            return Err(self.type_error("Generator.prototype.next called on non-object"));
        };
        // A live RegExp String Iterator in the learned layout: its state by
        // slot, no other kind tried first.
        if let Some([m, s, f]) = self
            .realm
            .rsi_layout
            .as_ref()
            .and_then(|l| l.peek(&self.realm, h))
        {
            return self.regexp_string_iter_step(h, m, s, f);
        }
        // A **live** Set/Map iterator (has `GEN_COLL`) re-reads the collection.
        if let Some(coll) = self
            .realm
            .get_property(h, GEN_COLL)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        {
            return self.live_collection_iter_next(h, coll);
        }
        // A **live** typed-array iterator (has `GEN_TA`) re-reads its live length.
        if let Some(ta) = self
            .realm
            .get_property(h, GEN_TA)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        {
            return self.live_typed_iter_next(h, ta);
        }
        // A **live** plain-array iterator (has `GEN_ARR`) re-reads its live length.
        if let Some(arr) = self
            .realm
            .get_property(h, GEN_ARR)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        {
            return self.live_array_iter_next(h, arr);
        }
        // A **lazy** RegExp String Iterator (has `RSI_MATCHER`) calls RegExpExec
        // on each `next()`.
        if self.realm.get_property(h, RSI_MATCHER).is_some() {
            return self.regexp_string_iter_next(h);
        }
        // A **lazy** String Iterator (has `GEN_STR`) decodes one code point.
        if let Some(s) = self.realm.get_property(h, GEN_STR) {
            return Ok(match string_iter_step(&mut self.realm, h, s) {
                Some(v) => self.iter_result(v, false),
                None => self.iter_result(NanBox::undefined(), true),
            });
        }
        let Some(buf) = self
            .realm
            .get_property(h, GEN_BUF)
            .and_then(|b| b.as_handle())
            .map(Handle::from_raw)
        else {
            return Err(self.type_error("Generator.prototype.next called on a non-generator"));
        };
        let (value, done) = buffer_iter_step(&mut self.realm, h, buf);
        Ok(self.iter_result(value, done))
    }

    /// `next()` for a **live** Set/Map iterator (see `make_live_collection_iterator`):
    /// re-reads the collection so a mutation mid-iteration is observed. Resumes
    /// after the last-yielded key (found by `SameValueZero`); if that key was
    /// deleted, resumes from its recorded position (the successor after the
    /// compacting delete); once the end is reached the iterator detaches (`GEN_DONE`).
    pub(crate) fn live_collection_iter_next(
        &mut self,
        h: Handle,
        coll: Handle,
    ) -> Result<NanBox, ExecError> {
        Ok(match collection_iter_step(&mut self.realm, h, coll) {
            Some(v) => self.iter_result(v, false),
            None => self.iter_result(NanBox::undefined(), true),
        })
    }

    /// A fresh 2-element `[key, value]` array for a Map/Set `entries()` result.
    fn new_iter_pair(&mut self, k: NanBox, v: NanBox) -> NanBox {
        NanBox::handle(self.realm.new_array(alloc::vec![k, v]).to_raw())
    }

    /// `next()` for a **live** typed-array iterator (see `make_live_typed_iterator`):
    /// re-reads the live length each step, so a resizable-buffer resize or an
    /// element write mid-iteration is observed. Iterates canonical integer indices
    /// `0..length`; an index that falls out of the (possibly shrunk) view yields
    /// `undefined`.
    pub(crate) fn live_typed_iter_next(
        &mut self,
        h: Handle,
        ta: Handle,
    ) -> Result<NanBox, ExecError> {
        // Once the cursor has passed the (live) length the iterator has completed
        // (`CreateArrayIterator`'s closure returned); it stays done even if the
        // backing buffer is later grown back in bounds.
        if self.realm.get_property(h, GEN_DONE).is_some() {
            return Ok(self.iter_result(NanBox::undefined(), true));
        }
        let kind = self
            .realm
            .get_property(h, GEN_KIND)
            .and_then(|n| n.as_number())
            .unwrap_or(0.0) as u8;
        let idx = self
            .realm
            .get_property(h, GEN_IDX)
            .and_then(|n| n.as_number())
            .unwrap_or(0.0) as usize;
        // Spec: each `next()` re-derives the buffer witness; if the view's
        // fixed-length range now exceeds a shrunk resizable buffer (or its buffer
        // was detached), `IsTypedArrayOutOfBounds` is true → throw a `TypeError`.
        // A *length-tracking* view re-spans instead (never out of bounds unless its
        // start offset itself is past the end), so it iterates its shrunk length.
        if self.typed_array_detached(ta) || self.realm.typed_array_out_of_bounds(ta) {
            return Err(self.type_error(
                "TypedArray iterator: the backing ArrayBuffer is out of bounds or detached",
            ));
        }
        // The live length (tracks a resizable backing buffer).
        let len = self.realm.typed_len(ta).unwrap_or(0);
        if idx >= len {
            self.realm
                .set_hidden_property(h, GEN_DONE, NanBox::boolean(true));
            return Ok(self.iter_result(NanBox::undefined(), true));
        }
        self.realm
            .set_hidden_property(h, GEN_IDX, NanBox::number((idx + 1) as f64));
        let value = match kind {
            0 => NanBox::number(idx as f64), // keys
            2 => {
                // entries: [index, element]
                let e = self
                    .realm
                    .typed_get(ta, idx)
                    .unwrap_or_else(NanBox::undefined);
                self.new_iter_pair(NanBox::number(idx as f64), e)
            }
            _ => self
                .realm
                .typed_get(ta, idx)
                .unwrap_or_else(NanBox::undefined),
        };
        Ok(self.iter_result(value, false))
    }

    /// `next()` for a **live** plain-array iterator (see `make_live_array_iterator`):
    /// re-reads `length` each step and `Get`s the element at the cursor, so a value
    /// appended/assigned after the iterator was created is observed. Once the cursor
    /// reaches the current length the iterator is exhausted (and stays done even if
    /// the array later grows again — matching the spec's monotonic index cursor).
    /// `Get(arr, ToString(i))`: a present slot of a plain array with no
    /// per-index side table is the element itself; anything else (a hole, an
    /// accessor, an array-like) takes the full `[[Get]]`.
    pub(crate) fn get_index(&mut self, arr: Handle, i: usize) -> Result<NanBox, ExecError> {
        if !self.realm.array_has_index_side_table(arr)
            && let Some(v) = self
                .realm
                .array_elements(arr)
                .and_then(|a| a.get(i).copied())
            && !v.is_hole()
        {
            return Ok(v);
        }
        self.read_member(arr, &alloc::format!("{i}"))
    }

    pub(crate) fn live_array_iter_next(
        &mut self,
        h: Handle,
        arr: Handle,
    ) -> Result<NanBox, ExecError> {
        Ok(match self.live_array_iter_step(h, arr)? {
            Some(v) => self.iter_result(v, false),
            None => self.iter_result(NanBox::undefined(), true),
        })
    }

    /// [`Self::live_array_iter_next`]'s step: the value (`None` once done).
    fn live_array_iter_step(
        &mut self,
        h: Handle,
        arr: Handle,
    ) -> Result<Option<NanBox>, ExecError> {
        // Once the cursor first reaches the (then-current) length, the underlying
        // generator completes; it stays done thereafter even if the array later
        // grows (a monotonic, latched cursor — matching `CreateArrayIterator`).
        if self.realm.get_property(h, GEN_DONE).is_some() {
            return Ok(None);
        }
        let kind = self
            .realm
            .get_property(h, GEN_KIND)
            .and_then(|n| n.as_number())
            .unwrap_or(0.0) as u8;
        let idx = self
            .realm
            .get_property(h, GEN_IDX)
            .and_then(|n| n.as_number())
            .unwrap_or(0.0) as usize;
        // Per `CreateArrayIterator`, each step re-derives `len = LengthOfArrayLike`.
        // A *real* array has a fast direct length; a generic array-like receiver
        // (e.g. an `arguments` object whose `@@iterator` is `%Array.prototype.values%`)
        // reads its `length` property (`ToLength(Get(O, "length"))`) instead.
        let len = match self.realm.array_length(arr) {
            Some(l) => l,
            None => self.array_like_length(arr)?,
        };
        if idx >= len {
            self.realm
                .set_hidden_property(h, GEN_DONE, NanBox::boolean(true));
            return Ok(None);
        }
        self.realm
            .set_hidden_property(h, GEN_IDX, NanBox::number((idx + 1) as f64));
        let value = match kind {
            0 => NanBox::number(idx as f64), // keys
            2 => {
                // entries: [index, element]
                let e = self.get_index(arr, idx)?;
                self.new_iter_pair(NanBox::number(idx as f64), e)
            }
            _ => self.get_index(arr, idx)?, // values
        };
        Ok(Some(value))
    }

    /// The eager-generator iterator's `return(v)`: mark exhausted, report done.
    pub(crate) fn gen_iter_return(&mut self, this: NanBox, v: NanBox) -> Result<NanBox, ExecError> {
        if let Some(h) = this.as_handle().map(Handle::from_raw)
            && let Some(buf) = self
                .realm
                .get_property(h, GEN_BUF)
                .and_then(|b| b.as_handle())
                .map(Handle::from_raw)
        {
            let len = self.realm.array_elements(buf).map_or(0, <[_]>::len);
            self.realm
                .set_hidden_property(h, GEN_IDX, NanBox::number(len as f64));
        }
        Ok(self.iter_result(v, true))
    }

    /// Builds an iterator-result object `{ value, done }`.
    pub(crate) fn iter_result(&mut self, value: NanBox, done: bool) -> NanBox {
        NanBox::handle(self.realm.new_iter_result(value, done).to_raw())
    }

    /// Whether `h` carries the `[[UnderlyingIterator]]`-bearing internal state of
    /// an Iterator Helper (a `map`/`filter`/`take`/`drop`/`flatMap` result, or an
    /// `Iterator.zip`/`zipKeyed` result — both share `%IteratorHelperPrototype%`).
    /// A helper already marked done keeps its brand.
    fn is_iter_helper(&mut self, h: Handle) -> bool {
        self.realm.get_property(h, HELPER_KIND).is_some()
            || self.realm.get_property(h, ZIP_ITERS).is_some()
            || self.realm.get_property(h, HELPER_DONE).is_some()
    }

    /// `%IteratorHelperPrototype%.next` — advances a lazy helper one step,
    /// pulling from the underlying iterator on demand.
    pub(crate) fn iter_helper_next(&mut self, this: NanBox) -> Result<NanBox, ExecError> {
        // Reentrancy guard (GeneratorValidate: if the helper is already executing,
        // throw a TypeError). Set the running flag, run the body, and clear it on
        // *every* path — capture the result before clearing (no `?`) so a thrown
        // body cannot leave the helper stuck "running".
        let Some(h) = this.as_handle().map(Handle::from_raw) else {
            return self.iter_helper_next_body(this);
        };
        // `Iterator.zip`/`zipKeyed` results share `%IteratorHelperPrototype%` but
        // drive several underlying iterators — route to the dedicated stepper.
        if self.realm.get_property(h, ZIP_ITERS).is_some() {
            return self.iter_zip_next(this);
        }
        if self
            .realm
            .get_property(h, HELPER_RUNNING)
            .is_some_and(|v| self.realm.truthy(v))
        {
            return Err(self.type_error("Iterator Helper is already running"));
        }
        self.realm
            .set_hidden_property(h, HELPER_RUNNING, NanBox::boolean(true));
        let result = self.iter_helper_next_body(this);
        self.realm
            .set_hidden_property(h, HELPER_RUNNING, NanBox::boolean(false));
        result
    }

    fn iter_helper_next_body(&mut self, this: NanBox) -> Result<NanBox, ExecError> {
        let Some(h) = this.as_handle().map(Handle::from_raw) else {
            return Err(self.type_error("Iterator Helper next called on non-object"));
        };
        // GeneratorValidate / RequireInternalSlot: `%IteratorHelperPrototype%.next`
        // is branded — calling it on anything that is not an Iterator Helper (a
        // generator object, say) is a TypeError, never a silent forward.
        if !self.is_iter_helper(h) {
            return Err(self.type_error("next called on a non-Iterator-Helper object"));
        }
        // A helper marked done returns `{ value: undefined, done: true }`.
        if self.realm.get_property(h, HELPER_DONE).is_some() {
            return Ok(self.iter_result(NanBox::undefined(), true));
        }
        let kind = self
            .realm
            .get_property(h, HELPER_KIND)
            .and_then(|k| k.as_handle())
            .map(Handle::from_raw)
            .and_then(|kh| self.realm.string_value(kh))
            .unwrap_or_default();
        let src = self
            .realm
            .get_property(h, HELPER_SOURCE)
            .unwrap_or(NanBox::undefined());
        let src_h = match src.as_handle().map(Handle::from_raw) {
            Some(s) => s,
            None => {
                self.mark_helper_done(h);
                return Ok(self.iter_result(NanBox::undefined(), true));
            }
        };
        let next = self
            .realm
            .get_property(h, HELPER_NEXT)
            .unwrap_or(NanBox::undefined());
        let f = self.realm.get_property(h, HELPER_FN);
        let result = self.iter_helper_step(h, &kind, src_h, next, f);
        match result {
            Ok(Some(v)) => Ok(self.iter_result(v, false)),
            Ok(None) => {
                self.mark_helper_done(h);
                Ok(self.iter_result(NanBox::undefined(), true))
            }
            Err(e) => {
                // An abrupt completion from the body marks the helper done (the
                // underlying iterator is treated as closed by the throw).
                self.mark_helper_done(h);
                Err(e)
            }
        }
    }

    fn mark_helper_done(&mut self, h: Handle) {
        self.realm
            .set_hidden_property(h, HELPER_DONE, NanBox::boolean(true));
    }

    /// Produces the next yielded value for a lazy helper (or `None` at end).
    fn iter_helper_step(
        &mut self,
        h: Handle,
        kind: &str,
        src_h: Handle,
        next: NanBox,
        f: Option<NanBox>,
    ) -> Result<Option<NanBox>, ExecError> {
        // The helper (which holds the source, its `next`, the callback and
        // the open inner iterator) is rooted across each step, so the
        // generator body or VM `next` it resumes may collect (see
        // `host_roots`).
        let mut sc = self.root_scope(&[
            NanBox::handle(h.to_raw()),
            NanBox::handle(src_h.to_raw()),
            next,
            f.unwrap_or(NanBox::undefined()),
        ]);
        match kind {
            "take" => {
                let rem = sc
                    .realm
                    .get_property(h, HELPER_LIMIT)
                    .and_then(|n| n.as_number())
                    .unwrap_or(0.0);
                if rem <= 0.0 {
                    // Limit reached: close the underlying iterator.
                    sc.iterator_close(src_h)?;
                    return Ok(None);
                }
                sc.realm
                    .set_hidden_property(h, HELPER_LIMIT, NanBox::number(rem - 1.0));
                sc.step(src_h, next)
            }
            "drop" => {
                let mut rem = sc
                    .realm
                    .get_property(h, HELPER_LIMIT)
                    .and_then(|n| n.as_number())
                    .unwrap_or(0.0);
                while rem > 0.0 {
                    if sc.iter_step_result(src_h, next)?.is_none() {
                        return Ok(None);
                    }
                    rem -= 1.0;
                }
                sc.realm
                    .set_hidden_property(h, HELPER_LIMIT, NanBox::number(0.0));
                sc.step(src_h, next)
            }
            "map" => match sc.step(src_h, next)? {
                Some(v) => {
                    let c = sc.helper_counter_incr(h);
                    let r = sc.call_helper_cb(src_h, f, &[v, NanBox::number(c)])?;
                    Ok(Some(r))
                }
                None => Ok(None),
            },
            "filter" => {
                // (The value yielded once kept: rooted across the call.)
                let slot = sc.held_mark();
                sc.hold(NanBox::undefined());
                loop {
                    match sc.step(src_h, next)? {
                        Some(v) => {
                            sc.set_held(slot, v);
                            let c = sc.helper_counter_incr(h);
                            let keep = sc.call_helper_cb(src_h, f, &[v, NanBox::number(c)])?;
                            if sc.realm.truthy(keep) {
                                return Ok(Some(v));
                            }
                        }
                        None => return Ok(None),
                    }
                }
            }
            // flatMap
            _ => {
                loop {
                    // Drain the current inner iterator first, if any.
                    if let Some(inner) = sc
                        .realm
                        .get_property(h, HELPER_INNER)
                        .and_then(|v| v.as_handle())
                        .map(Handle::from_raw)
                    {
                        let inner_next = sc
                            .realm
                            .get_property(h, HELPER_INNER_NEXT)
                            .unwrap_or(NanBox::undefined());
                        // `IfAbruptCloseIterator(innerNext, iterated)`: anything the
                        // inner step throws — a non-callable `next`, a throwing
                        // `next`, or a throwing `done`/`value` getter on its result
                        // — closes the **outer** iterator before propagating.
                        let stepped = match sc.step(inner, inner_next) {
                            Ok(v) => v,
                            Err(e) => {
                                let _ = sc.iterator_close(src_h);
                                return Err(e);
                            }
                        };
                        match stepped {
                            Some(v) => return Ok(Some(v)),
                            None => {
                                sc.realm
                                    .set_hidden_property(h, HELPER_INNER, NanBox::undefined());
                                sc.realm.delete_property(h, HELPER_INNER);
                            }
                        }
                    }
                    // Pull the next outer value and open its inner iterator.
                    match sc.step(src_h, next)? {
                        Some(v) => {
                            let c = sc.helper_counter_incr(h);
                            let mapped = sc.call_helper_cb(src_h, f, &[v, NanBox::number(c)])?;
                            let inner = sc.get_iterator_flattenable(mapped, src_h)?;
                            // `GetV(innerIterator, "next")` is part of
                            // GetIteratorFlattenable — a throwing accessor there also
                            // closes the outer iterator.
                            let inner_next = match sc.read_member(inner, "next") {
                                Ok(v) => v,
                                Err(e) => {
                                    let _ = sc.iterator_close(src_h);
                                    return Err(e);
                                }
                            };
                            sc.realm.set_hidden_property(
                                h,
                                HELPER_INNER,
                                NanBox::handle(inner.to_raw()),
                            );
                            sc.realm
                                .set_hidden_property(h, HELPER_INNER_NEXT, inner_next);
                        }
                        None => return Ok(None),
                    }
                }
            }
        }
    }

    fn helper_counter_incr(&mut self, h: Handle) -> f64 {
        let c = self
            .realm
            .get_property(h, HELPER_COUNTER)
            .and_then(|n| n.as_number())
            .unwrap_or(0.0);
        self.realm
            .set_hidden_property(h, HELPER_COUNTER, NanBox::number(c + 1.0));
        c
    }

    /// Invokes a helper callback; on an abrupt completion the underlying iterator
    /// is closed (then the error re-propagates). Made from `iter_helper_step`'s
    /// root scope (`call_cb`): an allocating callback may collect.
    fn call_helper_cb(
        &mut self,
        src_h: Handle,
        f: Option<NanBox>,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        let f = f.unwrap_or(NanBox::undefined());
        match self.call_cb(f, NanBox::undefined(), args) {
            Ok(v) => Ok(v),
            Err(e) => {
                let _ = self.iterator_close(src_h);
                Err(e)
            }
        }
    }

    /// `GetIteratorFlattenable(value, REJECT_PRIMITIVES)` for flatMap's inner step:
    /// the mapped value must be an object; if it has `[Symbol.iterator]` use it,
    /// else treat the object itself as an iterator. On a non-object the source is
    /// closed and a TypeError thrown.
    fn get_iterator_flattenable(
        &mut self,
        value: NanBox,
        src_h: Handle,
    ) -> Result<Handle, ExecError> {
        // GetIteratorFlattenable with REJECT_PRIMITIVES: a primitive (including a
        // string) is a TypeError; the source is closed first.
        if !self.is_object_value(value) {
            let _ = self.iterator_close(src_h);
            return Err(self.type_error("flatMap mapper must return an object"));
        }
        let vh = value.as_handle().map(Handle::from_raw).unwrap();
        // GetMethod(value, @@iterator).
        let iter_sym = self.well_known_symbol("iterator");
        let iter_key = self.member_key(iter_sym);
        let method = match self.read_member(vh, &iter_key) {
            Ok(m) => m,
            Err(e) => {
                let _ = self.iterator_close(src_h);
                return Err(e);
            }
        };
        match method.unpack() {
            // No `@@iterator`: a built-in iterable (array / Map / Set / generator)
            // drains; any other object is used directly as the iterator.
            Unpacked::Undefined | Unpacked::Null => {
                let is_builtin_iterable = self.realm.array_elements(vh).is_some()
                    || self.realm.collection_entries(vh).is_some()
                    || self.realm.get_property(vh, GEN_BUF).is_some();
                if is_builtin_iterable {
                    match self.get_iter_object(value) {
                        Ok(ih) => Ok(ih),
                        Err(e) => {
                            let _ = self.iterator_close(src_h);
                            Err(e)
                        }
                    }
                } else {
                    Ok(vh)
                }
            }
            // Present but not callable → close src + TypeError (GetMethod step 3).
            _ => {
                if !method
                    .as_handle()
                    .is_some_and(|r| self.is_callable(Handle::from_raw(r)))
                {
                    let _ = self.iterator_close(src_h);
                    return Err(self.type_error("flatMap: Symbol.iterator is not a function"));
                }
                let iterator = match self.call_with_this(method, value, &[]) {
                    Ok(it) => it,
                    Err(e) => {
                        let _ = self.iterator_close(src_h);
                        return Err(e);
                    }
                };
                if self.is_object_value(iterator) {
                    Ok(iterator.as_handle().map(Handle::from_raw).unwrap())
                } else {
                    let _ = self.iterator_close(src_h);
                    Err(self.type_error("flatMap: the iterator is not an object"))
                }
            }
        }
    }

    /// `%IteratorHelperPrototype%.return` — closes the helper (and its source).
    pub(crate) fn iter_helper_return(&mut self, this: NanBox) -> Result<NanBox, ExecError> {
        // Branded like `next`: a non-Iterator-Helper receiver is a TypeError.
        match this.as_handle().map(Handle::from_raw) {
            Some(h) if self.is_iter_helper(h) => {}
            _ => return Err(self.type_error("return called on a non-Iterator-Helper object")),
        }
        if let Some(h) = this.as_handle().map(Handle::from_raw) {
            // Zip/zipKeyed results share this prototype — close all sub-iterators.
            if self.realm.get_property(h, ZIP_ITERS).is_some() {
                return self.iter_zip_return(this);
            }
            let already_done = self.realm.get_property(h, HELPER_DONE).is_some();
            self.mark_helper_done(h);
            if !already_done {
                // For `flatMap`, an inner iterator may still be open — close it
                // first (its `return` is forwarded), then close the source.
                if let Some(inner) = self
                    .realm
                    .get_property(h, HELPER_INNER)
                    .and_then(|v| v.as_handle())
                    .map(Handle::from_raw)
                {
                    self.realm.delete_property(h, HELPER_INNER);
                    self.iterator_close(inner)?;
                }
                if let Some(src) = self
                    .realm
                    .get_property(h, HELPER_SOURCE)
                    .and_then(|v| v.as_handle())
                    .map(Handle::from_raw)
                {
                    self.iterator_close(src)?;
                }
            }
        }
        Ok(self.iter_result(NanBox::undefined(), true))
    }

    /// The cached `%IteratorHelperPrototype%`, read from the `Iterator` ctor slot.
    fn iter_helper_proto(&mut self) -> Option<Handle> {
        self.iter_ctor_slot(ITER_HELPER_PROTO_SLOT)
    }

    fn iter_ctor_slot(&mut self, slot: &str) -> Option<Handle> {
        // The **running realm's** `Iterator` (`enter_realm` swaps `global_scope`):
        // `otherRealm.Iterator.from(x)` must wrap in *that* realm's
        // `%WrapForValidIteratorPrototype%`.
        self.intrinsic_global("Iterator")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|c| self.realm.get_property(c, slot))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
    }

    /// `Iterator.from(O)`: if `O` is a string, iterate it; if `O` is already an
    /// object with a callable `next` *and* it inherits `%IteratorPrototype%`,
    /// return it unchanged; otherwise wrap it in a `%WrapForValidIterator%`.
    pub(crate) fn iterator_from(&mut self, src: NanBox) -> Result<NanBox, ExecError> {
        // GetIteratorFlattenable(src, iterate-string-primitives): `src` must be an
        // Object or a primitive String; any other primitive is a TypeError.
        let src_h = src.as_handle().map(Handle::from_raw);
        let is_string_prim = src_h.is_some_and(|h| self.realm.is_string_handle(h));
        if !self.is_object_value(src) && !is_string_prim {
            let m = self.new_str("Iterator.from called on a non-object");
            return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
        }
        // Both an Object and a primitive String flow through the same GetMethod
        // path below: for a primitive String, `src` is a heap string cell used as
        // its own receiver, so `read_member`/`call_with_this` fire a redefined
        // `String.prototype[@@iterator]` getter/method with a *string* receiver
        // (`GetV` primitive-receiver semantics), while a `String` wrapper observes
        // an object receiver.
        let h = src_h.unwrap();
        // method = GetMethod(src, @@iterator): the getter fires with `this` = src
        // (so a `String.prototype[@@iterator]` getter observes a string receiver
        // for a primitive, an object receiver for a wrapper).
        let iter_sym = self.well_known_symbol("iterator");
        let iter_key = self.member_key(iter_sym);
        let method = if is_string_prim {
            // `GetV(src, @@iterator)` for a *primitive* String: walk the wrapper's
            // prototype chain (`String.prototype`) for the property, firing an
            // accessor getter with the **primitive** as the receiver — so a
            // redefined `String.prototype[@@iterator]` getter observes
            // `typeof this === "string"`. The built-in `@@iterator` is not a
            // materialized property, so an unmodified chain yields `undefined`
            // here and falls through to the built-in string iteration below.
            let wrapper = self.coerce_to_object(src);
            let mut cur = wrapper.as_handle().map(Handle::from_raw);
            let mut m = NanBox::undefined();
            while let Some(o) = cur {
                if let Some((getter, _)) = self.realm.accessor(o, &iter_key) {
                    if !matches!(getter.unpack(), Unpacked::Undefined) {
                        m = self.call_with_this(getter, src, &[])?;
                    }
                    break;
                }
                if self.realm.has_own(o, &iter_key) {
                    m = self
                        .realm
                        .get_property(o, &iter_key)
                        .unwrap_or_else(NanBox::undefined);
                    break;
                }
                cur = self.realm.object_proto(o);
            }
            m
        } else {
            self.read_member(h, &iter_key)?
        };
        let iterator = match method.unpack() {
            Unpacked::Undefined | Unpacked::Null => {
                // No `@@iterator` (GetMethod → undefined): a built-in iterable
                // (array / string-wrapper / Map / Set / generator) drains to a
                // generator; any other object is used directly as the iterator
                // (GetIteratorDirect — no `next` validation at this step).
                let is_string_wrapper = self
                    .realm
                    .get_property(h, PRIM_WRAP)
                    .and_then(|p| p.as_handle())
                    .map(Handle::from_raw)
                    .is_some_and(|ph| self.realm.is_string_handle(ph));
                let is_builtin_iterable = is_string_wrapper
                    || is_string_prim
                    || self.realm.array_elements(h).is_some()
                    || self.realm.collection_entries(h).is_some()
                    || self.realm.get_property(h, GEN_BUF).is_some();
                if is_builtin_iterable {
                    let vals = self.iterate_values(src)?;
                    self.make_generator(vals)
                } else {
                    src
                }
            }
            _ => {
                // Present but not callable → TypeError (GetMethod step 3).
                if !method
                    .as_handle()
                    .is_some_and(|r| self.is_callable(Handle::from_raw(r)))
                {
                    return Err(self.type_error("Iterator.from: Symbol.iterator is not a function"));
                }
                self.call_with_this(method, src, &[])?
            }
        };
        // Step 5: the iterator must be an Object.
        if !self.is_object_value(iterator) {
            return Err(self.type_error("Iterator.from: not an iterator"));
        }
        let ih = iterator.as_handle().map(Handle::from_raw).unwrap();
        // `GetIteratorDirect(iterator)` — the tail of GetIteratorFlattenable —
        // reads `next` **before** the `%Iterator%` brand check below, so a Proxy
        // iterator observes `get next` then `getPrototypeOf` in that order (the
        // value is discarded when the iterator is returned unwrapped).
        let next = self.read_member(ih, "next")?;
        // `OrdinaryHasInstance(%Iterator%, iterator)`: walk the `[[Prototype]]`
        // chain through `get_proto_of`, so a Proxy's `getPrototypeOf` trap fires
        // (bounded against a trap returning a cycle).
        if self.iterator_proto_in_chain(ih)? {
            return Ok(iterator);
        }
        self.wrap_iterator_value(iterator, next)
    }

    /// `OrdinaryHasInstance(%Iterator%, h)`: whether `%Iterator.prototype%` is on
    /// `h`'s `[[Prototype]]` chain, walked through the proxy-aware `get_proto_of`.
    fn iterator_proto_in_chain(&mut self, h: Handle) -> Result<bool, ExecError> {
        // `%Iterator%` is the intrinsic of the realm running `Iterator.from`, not
        // the caller's — `otherRealm.Iterator.from(mainRealmIterator)` must wrap.
        let Some(iter_proto) = self
            .intrinsic_global("Iterator")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|c| self.realm.get_property(c, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
        else {
            return Ok(false);
        };
        let mut cur = h;
        for _ in 0..100_000 {
            let Some(p) = self.get_proto_of(cur)?.as_handle().map(Handle::from_raw) else {
                return Ok(false);
            };
            if p == iter_proto {
                return Ok(true);
            }
            cur = p;
        }
        Ok(false)
    }

    /// Wraps an iterator object in a fresh `%WrapForValidIterator%` whose
    /// `next`/`return` forward to the wrapped iterator. `next` is the already-read
    /// `[[NextMethod]]` from GetIteratorDirect.
    fn wrap_iterator_value(&mut self, iterator: NanBox, next: NanBox) -> Result<NanBox, ExecError> {
        let proto = self.iter_ctor_slot(ITER_WRAP_PROTO_SLOT);
        let h = self.realm.new_object_with_proto(proto);
        self.realm.set_hidden_property(h, HELPER_SOURCE, iterator);
        self.realm.set_hidden_property(h, HELPER_NEXT, next);
        Ok(NanBox::handle(h.to_raw()))
    }

    /// Whether `h` inherits the generic `Array.prototype` methods through its
    /// `[[Prototype]]` chain — true when an actual `Array` (e.g. an object whose
    /// prototype was set to `[...]`) or the realm's `Array.prototype` itself is
    /// in the chain. Used to decide, for a direct `obj.reduce(...)` call, whether
    /// `obj` should be treated as an array-like (its inherited array method runs)
    /// rather than reporting "reduce is not a function".
    pub(crate) fn inherits_array_proto(&mut self, h: Handle) -> bool {
        let array_proto = self
            .intrinsic_global("Array")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|c| self.realm.get_property(c, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw);
        let mut cur = self.realm.object_proto(h);
        while let Some(c) = cur {
            if Some(c) == array_proto || self.realm.is_array(c) {
                return true;
            }
            cur = self.realm.object_proto(c);
        }
        false
    }

    /// Whether `h`'s prototype chain includes `%IteratorPrototype%`.
    pub(crate) fn inherits_iterator_proto(&mut self, h: Handle) -> bool {
        let Some(iter_proto) = self
            .intrinsic_global("Iterator")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|c| self.realm.get_property(c, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
        else {
            return false;
        };
        let mut cur = self.realm.object_proto(h);
        while let Some(c) = cur {
            if c == iter_proto {
                return true;
            }
            cur = self.realm.object_proto(c);
        }
        false
    }

    /// `%WrapForValidIteratorPrototype%.next` — forwards to the wrapped `next`.
    /// Requires the `[[Iterated]]` internal slot (`HELPER_SOURCE`).
    pub(crate) fn iter_wrap_next(&mut self, this: NanBox) -> Result<NanBox, ExecError> {
        let Some(h) = this.as_handle().map(Handle::from_raw) else {
            return Err(self.type_error("next called on non-object"));
        };
        // RequireInternalSlot(O, [[Iterated]]).
        let Some(src) = self.realm.get_property(h, HELPER_SOURCE) else {
            return Err(self
                .type_error("%WrapForValidIteratorPrototype%.next requires an [[Iterated]] slot"));
        };
        let next = self
            .realm
            .get_property(h, HELPER_NEXT)
            .unwrap_or(NanBox::undefined());
        // (A VM `next` may collect: what this frame holds is rooted, see
        // `host_roots`.)
        let mut sc = self.root_scope(&[this, src, next]);
        sc.call_next(next, src)
    }

    /// `%WrapForValidIteratorPrototype%.return` — forwards to the wrapped iterator's
    /// `return` (if callable), else returns `{ value: undefined, done: true }`.
    /// Requires the `[[Iterated]]` internal slot (`HELPER_SOURCE`).
    pub(crate) fn iter_wrap_return(&mut self, this: NanBox) -> Result<NanBox, ExecError> {
        let Some(h) = this.as_handle().map(Handle::from_raw) else {
            return Err(
                self.type_error("%WrapForValidIteratorPrototype%.return requires an object")
            );
        };
        // RequireInternalSlot(O, [[Iterated]]) — a plain object (no wrapped
        // iterator) throws a TypeError *before* any user `return` is read/called.
        let Some(src) = self
            .realm
            .get_property(h, HELPER_SOURCE)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        else {
            return Err(self.type_error(
                "%WrapForValidIteratorPrototype%.return requires an [[Iterated]] slot",
            ));
        };
        let ret = self.read_member(src, "return")?;
        if ret
            .as_handle()
            .is_some_and(|r| self.is_callable(Handle::from_raw(r)))
        {
            return self.call_with_this(ret, NanBox::handle(src.to_raw()), &[]);
        }
        Ok(self.iter_result(NanBox::undefined(), true))
    }

    /// `Iterator.concat(...items)`: each item must be an object with a
    /// `[Symbol.iterator]` method (read eagerly, in order); the result is a lazy
    /// iterator that yields all of the first's values, then the second's, etc.
    pub(crate) fn iterator_concat(&mut self, items: &[NanBox]) -> Result<NanBox, ExecError> {
        // Validate every argument up front (per spec: each item's `@@iterator`
        // method is read via GetMethod *once*, in order, before producing the
        // result). Store the captured methods so iteration re-invokes them instead
        // of re-reading `@@iterator` (a getter must fire exactly once).
        let mut sources: Vec<NanBox> = Vec::with_capacity(items.len());
        let mut methods: Vec<NanBox> = Vec::with_capacity(items.len());
        let iter_sym = self.well_known_symbol("iterator");
        let iter_key = self.member_key(iter_sym);
        for it in items {
            if !self.is_object_value(*it) {
                return Err(self.type_error("Iterator.concat argument is not an object"));
            }
            let h = it.as_handle().map(Handle::from_raw).unwrap();
            // GetMethod(item, @@iterator): the getter fires here, once.
            let method = self.read_member(h, &iter_key)?;
            let has_method = match method.unpack() {
                Unpacked::Undefined | Unpacked::Null => false,
                _ => {
                    // Present but not callable → TypeError (GetMethod step 3).
                    if !method
                        .as_handle()
                        .is_some_and(|r| self.is_callable(Handle::from_raw(r)))
                    {
                        return Err(
                            self.type_error("Iterator.concat: Symbol.iterator is not a function")
                        );
                    }
                    true
                }
            };
            // A built-in iterable (array/string/Map/Set/generator) exposes no
            // readable `@@iterator`; it is drained directly at iteration time.
            let is_builtin_iterable = self.realm.array_elements(h).is_some()
                || self.realm.is_string_handle(h)
                || self.realm.collection_entries(h).is_some()
                || self.realm.get_property(h, GEN_BUF).is_some();
            if !has_method && !is_builtin_iterable {
                return Err(self.type_error("Iterator.concat argument is not iterable"));
            }
            sources.push(*it);
            methods.push(if has_method {
                method
            } else {
                NanBox::undefined()
            });
        }
        let arr = self.realm.new_array(sources);
        let methods_arr = self.realm.new_array(methods);
        let proto = self.iter_ctor_slot(ITER_CONCAT_PROTO_SLOT);
        let h = self.realm.new_object_with_proto(proto);
        self.realm
            .set_hidden_property(h, HELPER_SOURCE, NanBox::handle(arr.to_raw()));
        self.realm
            .set_hidden_property(h, HELPER_METHODS, NanBox::handle(methods_arr.to_raw()));
        self.realm
            .set_hidden_property(h, HELPER_COUNTER, NanBox::number(0.0));
        Ok(NanBox::handle(h.to_raw()))
    }

    /// Returns an iterator *object* for an iterable `value`: invokes its
    /// `[Symbol.iterator]` if callable, else (for a built-in iterable) drains it
    /// into a fresh generator. Errors if `value` is not iterable.
    pub(crate) fn get_iter_object(&mut self, value: NanBox) -> Result<Handle, ExecError> {
        let Some(vh) = value.as_handle().map(Handle::from_raw) else {
            // A **primitive** (number/boolean) is still iterable when its wrapper
            // prototype carries `@@iterator`: `GetMethod(V, @@iterator)` is
            // `GetV(V, P)` = `ToObject(V).[[Get]](P, V)`, and the method is then
            // called with the *primitive* as its `this` — so a strict
            // `Number.prototype[@@iterator]` sees `typeof this === "number"`.
            if matches!(value.unpack(), Unpacked::Undefined | Unpacked::Null) {
                return Err(self.not_iterable(value));
            }
            let boxed = self.coerce_to_object(value);
            let Some(bh) = boxed.as_handle().map(Handle::from_raw) else {
                return Err(self.not_iterable(value));
            };
            let f = self.find_iterator_fn_recv(bh, value)?.filter(|f| {
                f.as_handle()
                    .is_some_and(|r| self.is_callable(Handle::from_raw(r)))
            });
            let Some(fv) = f else {
                return Err(self.not_iterable(value));
            };
            let it = self.call_with_this(fv, value, &[])?;
            return match it.as_handle().map(Handle::from_raw) {
                Some(ih) => Ok(ih),
                None => {
                    Err(self.type_error("Result of the Symbol.iterator method is not an object"))
                }
            };
        };
        let iter_fn = self.find_iterator_fn(vh)?;
        if let Some(fv) = iter_fn
            && fv
                .as_handle()
                .is_some_and(|r| self.is_callable(Handle::from_raw(r)))
        {
            let it = self.call_with_this(fv, value, &[])?;
            return match it.as_handle().map(Handle::from_raw) {
                Some(ih) => Ok(ih),
                None => {
                    Err(self.type_error("Result of the Symbol.iterator method is not an object"))
                }
            };
        }
        // (An Array or a string with no `@@iterator` anywhere on its chain is
        // not iterable: `GetMethod` found nothing to call.)
        if self.realm.collection_entries(vh).is_some()
            || self.realm.get_property(vh, GEN_BUF).is_some()
        {
            let vals = self.iterate_values(value)?;
            let g = self.make_generator(vals);
            return Ok(g.as_handle().map(Handle::from_raw).unwrap());
        }
        Err(self.not_iterable(value))
    }

    /// `Iterator.zip(iterables, options)` / `Iterator.zipKeyed(iterables, options)`
    /// (the `joint-iteration` proposal). Reads the options (`mode`, and — only for
    /// `"longest"` — `padding`) *before* touching the iterables, opens each
    /// underlying iterator in order (`GetIteratorFlattenable`, interleaved with the
    /// iteration of `iterables` itself for the positional form), then returns a lazy
    /// `%IteratorHelperPrototype%` result whose `next` drives all sub-iterators one
    /// step at a time honoring the shortest/longest/strict mode. On any abrupt
    /// completion while opening, the already-opened iterators are closed in reverse.
    pub(crate) fn iterator_zip(
        &mut self,
        iterables: NanBox,
        options: NanBox,
        keyed: bool,
    ) -> Result<NanBox, ExecError> {
        let what = if keyed {
            "Iterator.zipKeyed"
        } else {
            "Iterator.zip"
        };
        // 1. iterables must be an Object.
        if !self.is_object_value(iterables) {
            return Err(self.type_error(&alloc::format!("{what}: iterables is not an object")));
        }
        // 2. GetOptionsObject(options): undefined → treated as absent; else Object.
        let opts_h = match options.unpack() {
            Unpacked::Undefined => None,
            _ => {
                if !self.is_object_value(options) {
                    return Err(
                        self.type_error(&alloc::format!("{what}: options is not an object"))
                    );
                }
                Some(options.as_handle().map(Handle::from_raw).unwrap())
            }
        };
        // 3-5. mode = Get(options, "mode"); default "shortest". The value must be
        // exactly one of the three primitive strings (no coercion, String wrappers
        // rejected) or undefined.
        let mode_val = match opts_h {
            Some(oh) => self.read_member(oh, "mode")?,
            None => NanBox::undefined(),
        };
        let mode = if matches!(mode_val.unpack(), Unpacked::Undefined) {
            0u8
        } else if !self.is_object_value(mode_val)
            && let Some(s) = mode_val
                .as_handle()
                .map(Handle::from_raw)
                .and_then(|mh| self.realm.string_value(mh))
        {
            match s.as_str() {
                "shortest" => 0,
                "longest" => 1,
                "strict" => 2,
                _ => {
                    return Err(self.type_error(&alloc::format!(
                        "{what}: mode must be 'shortest', 'longest', or 'strict'"
                    )));
                }
            }
        } else {
            return Err(self.type_error(&alloc::format!(
                "{what}: mode must be 'shortest', 'longest', or 'strict'"
            )));
        };
        // 6-7. paddingOption = Get(options, "padding") — read *before* the iterables,
        // and only when mode is "longest". Must be undefined or an Object.
        let mut padding_opt = NanBox::undefined();
        if mode == 1
            && let Some(oh) = opts_h
        {
            padding_opt = self.read_member(oh, "padding")?;
            if !matches!(padding_opt.unpack(), Unpacked::Undefined)
                && !self.is_object_value(padding_opt)
            {
                return Err(self.type_error(&alloc::format!("{what}: padding is not an object")));
            }
        }
        // The arguments, the padding option and every iterator, `next` method,
        // key and padding value gathered below are rooted while the iterables
        // and the padding are stepped (see `host_roots`): a generator body they
        // resume may collect.
        let mut sc = self.root_scope(&[iterables, options, padding_opt]);
        // 8-12. Open each underlying iterator (in order). The positional form
        // iterates `iterables` itself; the keyed form walks its own enumerable keys.
        let mut iters: Vec<NanBox> = Vec::new();
        let mut nexts: Vec<NanBox> = Vec::new();
        let mut keys: Vec<NanBox> = Vec::new();
        if keyed {
            let ih = iterables.as_handle().map(Handle::from_raw).unwrap();
            sc.zip_open_keyed(ih, &mut iters, &mut nexts, &mut keys)?;
        } else {
            Self::zip_open_positional(&mut sc, iterables, &mut iters, &mut nexts)?;
        }
        let iter_count = iters.len();
        // 14. padding (longest mode only).
        let mut padding: Vec<NanBox> = Vec::new();
        if mode == 1 {
            if matches!(padding_opt.unpack(), Unpacked::Undefined) {
                padding.resize(iter_count, NanBox::undefined());
            } else if keyed {
                // Per-key Get(paddingOption, key).
                let ph = padding_opt.as_handle().map(Handle::from_raw).unwrap();
                for key in &keys {
                    let name = sc.member_key(*key);
                    match sc.read_member(ph, &name) {
                        Ok(v) => {
                            sc.hold(v);
                            padding.push(v);
                        }
                        Err(e) => return Err(sc.zip_close_throw(&iters, e)),
                    }
                }
            } else {
                Self::zip_iterate_padding(&mut sc, padding_opt, &iters, &mut padding, iter_count)?;
            }
        }
        while padding.len() < iter_count {
            padding.push(NanBox::undefined());
        }
        // Build the lazy result object (a `%IteratorHelperPrototype%` instance).
        let proto = sc.iter_helper_proto();
        let h = sc.realm.new_object_with_proto(proto);
        let iters_arr = sc.realm.new_array(iters);
        let nexts_arr = sc.realm.new_array(nexts);
        let pad_arr = sc.realm.new_array(padding);
        let fin: Vec<NanBox> = (0..iter_count).map(|_| NanBox::boolean(false)).collect();
        let fin_arr = sc.realm.new_array(fin);
        sc.realm
            .set_hidden_property(h, ZIP_ITERS, NanBox::handle(iters_arr.to_raw()));
        sc.realm
            .set_hidden_property(h, ZIP_NEXTS, NanBox::handle(nexts_arr.to_raw()));
        sc.realm
            .set_hidden_property(h, ZIP_MODE, NanBox::number(f64::from(mode)));
        sc.realm
            .set_hidden_property(h, ZIP_PADDING, NanBox::handle(pad_arr.to_raw()));
        sc.realm
            .set_hidden_property(h, ZIP_FINISHED, NanBox::handle(fin_arr.to_raw()));
        if keyed {
            let keys_arr = sc.realm.new_array(keys);
            sc.realm
                .set_hidden_property(h, ZIP_KEYS, NanBox::handle(keys_arr.to_raw()));
        }
        Ok(NanBox::handle(h.to_raw()))
    }

    /// GetIterator(iterables) then, interleaved, `IteratorStepValue` +
    /// `GetIteratorFlattenable` for each element (positional `Iterator.zip`). On an
    /// abrupt step the opened iterators are closed (reverse); on an abrupt flatten
    /// the opened iterators *and* the input iterator are closed (reverse of
    /// « inputIter » ++ iters).
    ///
    /// Runs in the caller's root scope `sc`, which holds the input iterator
    /// and each iterator and `next` opened, so the input's steps may collect.
    fn zip_open_positional(
        sc: &mut RootScope<'_>,
        iterables: NanBox,
        iters: &mut Vec<NanBox>,
        nexts: &mut Vec<NanBox>,
    ) -> Result<(), ExecError> {
        let input_ih = sc.get_iter_object(iterables)?;
        let input_next = sc.read_member(input_ih, "next")?;
        sc.hold(NanBox::handle(input_ih.to_raw()));
        sc.hold(input_next);
        loop {
            match sc.step(input_ih, input_next) {
                Ok(None) => break,
                Ok(Some(v)) => match sc.zip_get_iterator_flattenable(v) {
                    Ok((ih, next)) => {
                        let ih = NanBox::handle(ih.to_raw());
                        sc.hold(ih);
                        sc.hold(next);
                        iters.push(ih);
                        nexts.push(next);
                    }
                    Err(e) => {
                        // « inputIter » ++ iters, reverse: iters (reverse) then input.
                        let err = sc.zip_close_throw(iters, e);
                        let _ = sc.iterator_close(input_ih);
                        return Err(err);
                    }
                },
                Err(e) => return Err(sc.zip_close_throw(iters, e)),
            }
        }
        Ok(())
    }

    /// Walks `iterables`' own keys ([[OwnPropertyKeys]] order, strings then symbols),
    /// and for each *enumerable* key whose value is not undefined opens an iterator
    /// (`GetIteratorFlattenable`) — the keyed `Iterator.zipKeyed` form. On any abrupt
    /// completion the already-opened iterators are closed in reverse.
    fn zip_open_keyed(
        &mut self,
        iterables: Handle,
        iters: &mut Vec<NanBox>,
        nexts: &mut Vec<NanBox>,
        keys: &mut Vec<NanBox>,
    ) -> Result<(), ExecError> {
        let all_keys = self.own_property_keys_values(iterables)?;
        for key in all_keys {
            let name = self.member_key(key);
            let desc = match self.descriptor_of(iterables, &name) {
                Ok(d) => d,
                Err(e) => return Err(self.zip_close_throw(iters, e)),
            };
            if matches!(desc.unpack(), Unpacked::Undefined) {
                continue;
            }
            let enumerable = desc
                .as_handle()
                .map(Handle::from_raw)
                .and_then(|dh| self.realm.get_property(dh, "enumerable"))
                .is_some_and(|v| self.realm.truthy(v));
            if !enumerable {
                continue;
            }
            let value = match self.read_member(iterables, &name) {
                Ok(v) => v,
                Err(e) => return Err(self.zip_close_throw(iters, e)),
            };
            if matches!(value.unpack(), Unpacked::Undefined) {
                continue;
            }
            match self.zip_get_iterator_flattenable(value) {
                Ok((ih, next)) => {
                    // (Rooted in the caller's scope, `iterator_zip`'s.)
                    let ih = NanBox::handle(ih.to_raw());
                    self.root_hold(key);
                    self.root_hold(ih);
                    self.root_hold(next);
                    keys.push(key);
                    iters.push(ih);
                    nexts.push(next);
                }
                Err(e) => return Err(self.zip_close_throw(iters, e)),
            }
        }
        Ok(())
    }

    /// `GetIteratorFlattenable(value, reject-primitives)`: the value must be an
    /// Object; use its `[Symbol.iterator]` if present (call it), else the object
    /// itself is the iterator. Returns the iterator and its (once-read) `next`.
    fn zip_get_iterator_flattenable(
        &mut self,
        value: NanBox,
    ) -> Result<(Handle, NanBox), ExecError> {
        if !self.is_object_value(value) {
            return Err(self.type_error("Iterator.zip: an iterable is not an object"));
        }
        let vh = value.as_handle().map(Handle::from_raw).unwrap();
        let iter_sym = self.well_known_symbol("iterator");
        let iter_key = self.member_key(iter_sym);
        let method = self.read_member(vh, &iter_key)?;
        let iterator = match method.unpack() {
            Unpacked::Undefined | Unpacked::Null => value,
            _ => {
                if !method
                    .as_handle()
                    .is_some_and(|r| self.is_callable(Handle::from_raw(r)))
                {
                    return Err(self.type_error("Iterator.zip: Symbol.iterator is not a function"));
                }
                self.call_with_this(method, value, &[])?
            }
        };
        if !self.is_object_value(iterator) {
            return Err(self.type_error("Iterator.zip: the iterator is not an object"));
        }
        let ih = iterator.as_handle().map(Handle::from_raw).unwrap();
        let next = self.read_member(ih, "next")?;
        Ok((ih, next))
    }

    /// Iterates the `padding` iterable (positional longest mode) exactly `iter_count`
    /// times, filling any remaining slots (and every slot after it is exhausted) with
    /// undefined; if the padding iterator was not exhausted it is closed. An abrupt
    /// completion closes the opened sub-iterators (reverse) and propagates.
    ///
    /// Runs in the caller's root scope `sc` (which holds `iters`), holding
    /// the padding iterator and values, so its steps may collect.
    fn zip_iterate_padding(
        sc: &mut RootScope<'_>,
        padding_opt: NanBox,
        iters: &[NanBox],
        padding: &mut Vec<NanBox>,
        iter_count: usize,
    ) -> Result<(), ExecError> {
        let pad_ih = match sc.get_iter_object(padding_opt) {
            Ok(h) => h,
            Err(e) => return Err(sc.zip_close_throw(iters, e)),
        };
        let pad_next = match sc.read_member(pad_ih, "next") {
            Ok(n) => n,
            Err(e) => return Err(sc.zip_close_throw(iters, e)),
        };
        sc.hold(NanBox::handle(pad_ih.to_raw()));
        sc.hold(pad_next);
        let mut using = true;
        for _ in 0..iter_count {
            if using {
                match sc.step(pad_ih, pad_next) {
                    Ok(Some(v)) => {
                        sc.hold(v);
                        padding.push(v);
                    }
                    Ok(None) => {
                        using = false;
                        padding.push(NanBox::undefined());
                    }
                    Err(e) => return Err(sc.zip_close_throw(iters, e)),
                }
            } else {
                padding.push(NanBox::undefined());
            }
        }
        if using && let Err(e) = sc.iterator_close(pad_ih) {
            return Err(sc.zip_close_throw(iters, e));
        }
        Ok(())
    }

    /// `IteratorCloseAll(list, ThrowCompletion(e))`: closes a plain list of iterator
    /// handles in reverse order, swallowing every `return()` error, and returns the
    /// original throw `e` (which always propagates).
    fn zip_close_throw(&mut self, iters: &[NanBox], e: ExecError) -> ExecError {
        for it in iters.iter().rev() {
            if let Some(ih) = it.as_handle().map(Handle::from_raw) {
                let _ = self.iterator_close(ih);
            }
        }
        e
    }

    /// Whether the `fin` flag at index `i` is set (a two-step read to avoid holding
    /// an immutable `realm` borrow across the mutable `get_element`).
    fn zip_fin(&mut self, fin: Handle, i: usize) -> bool {
        let v = self.realm.get_element(fin, i);
        self.realm.truthy(v)
    }

    /// `IteratorCloseAll(openIters, NormalCompletion)` over a zip result's recorded
    /// state: closes every still-open iterator (finished flag false) in reverse index
    /// order (= reverse of the insertion-ordered `openIters` list), marking each
    /// finished. The first thrown `return()` becomes the completion.
    fn zip_close_open_normal(&mut self, iters: Handle, fin: Handle) -> Result<(), ExecError> {
        let mut completion = Ok(());
        let count = self.realm.array_elements(iters).map_or(0, <[_]>::len);
        for i in (0..count).rev() {
            if self.zip_fin(fin, i) {
                continue;
            }
            self.realm.set_element(fin, i, NanBox::boolean(true));
            let Some(ih) = self
                .realm
                .get_element(iters, i)
                .as_handle()
                .map(Handle::from_raw)
            else {
                continue;
            };
            match &completion {
                Ok(()) => {
                    if let Err(e) = self.iterator_close(ih) {
                        completion = Err(e);
                    }
                }
                Err(_) => {
                    let _ = self.iterator_close(ih);
                }
            }
        }
        completion
    }

    /// `IteratorCloseAll(openIters, ThrowCompletion(e))`: closes every still-open
    /// iterator (reverse index order), swallows their errors, returns the throw `e`.
    fn zip_close_open_throw(&mut self, iters: Handle, fin: Handle, e: ExecError) -> ExecError {
        let count = self.realm.array_elements(iters).map_or(0, <[_]>::len);
        for i in (0..count).rev() {
            if self.zip_fin(fin, i) {
                continue;
            }
            self.realm.set_element(fin, i, NanBox::boolean(true));
            if let Some(ih) = self
                .realm
                .get_element(iters, i)
                .as_handle()
                .map(Handle::from_raw)
            {
                let _ = self.iterator_close(ih);
            }
        }
        e
    }

    /// `%IteratorHelperPrototype%.next` for an `Iterator.zip`/`zipKeyed` result:
    /// runs one closure step (with the shared reentrancy guard), wrapping the result.
    pub(crate) fn iter_zip_next(&mut self, this: NanBox) -> Result<NanBox, ExecError> {
        let Some(h) = this.as_handle().map(Handle::from_raw) else {
            return Err(self.type_error("Zip Iterator next called on non-object"));
        };
        // Reentrancy guard (GeneratorValidate: already executing → TypeError).
        if self
            .realm
            .get_property(h, HELPER_RUNNING)
            .is_some_and(|v| self.realm.truthy(v))
        {
            return Err(self.type_error("Iterator Helper is already running"));
        }
        if self.realm.get_property(h, ZIP_DONE).is_some() {
            return Ok(self.iter_result(NanBox::undefined(), true));
        }
        self.realm
            .set_hidden_property(h, HELPER_RUNNING, NanBox::boolean(true));
        let result = self.zip_step(h);
        self.realm
            .set_hidden_property(h, HELPER_RUNNING, NanBox::boolean(false));
        match result {
            Ok(Some(v)) => {
                // A yielded value moves the generator to "suspended-yield".
                self.realm
                    .set_hidden_property(h, ZIP_STARTED, NanBox::boolean(true));
                Ok(self.iter_result(v, false))
            }
            Ok(None) => {
                self.realm
                    .set_hidden_property(h, ZIP_DONE, NanBox::boolean(true));
                Ok(self.iter_result(NanBox::undefined(), true))
            }
            Err(e) => {
                self.realm
                    .set_hidden_property(h, ZIP_DONE, NanBox::boolean(true));
                Err(e)
            }
        }
    }

    /// One `IteratorZip` closure step: produces the next zipped array (`zip`) or
    /// null-prototype object (`zipKeyed`), or `None` when the whole zip is done.
    fn zip_step(&mut self, h: Handle) -> Result<Option<NanBox>, ExecError> {
        // The zip (which holds the iterators, their `next` methods and the
        // padding) and the values gathered this step are rooted across each
        // step (see `host_roots`).
        let mut sc = self.root_scope(&[NanBox::handle(h.to_raw())]);
        let iters = sc
            .realm
            .get_property(h, ZIP_ITERS)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .unwrap();
        let nexts = sc
            .realm
            .get_property(h, ZIP_NEXTS)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .unwrap();
        let fin = sc
            .realm
            .get_property(h, ZIP_FINISHED)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .unwrap();
        let padding = sc
            .realm
            .get_property(h, ZIP_PADDING)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .unwrap();
        let mode = sc
            .realm
            .get_property(h, ZIP_MODE)
            .and_then(|n| n.as_number())
            .unwrap_or(0.0) as u8;
        let count = sc.realm.array_elements(iters).map_or(0, <[_]>::len);
        // If openIters is empty, the zip is done.
        if (0..count).all(|i| sc.zip_fin(fin, i)) {
            return Ok(None);
        }
        let mut results: Vec<NanBox> = Vec::with_capacity(count);
        for i in 0..count {
            if sc.zip_fin(fin, i) {
                // A finished iterator (longest) contributes its padding value.
                results.push(sc.realm.get_element(padding, i));
                continue;
            }
            let ih = sc
                .realm
                .get_element(iters, i)
                .as_handle()
                .map(Handle::from_raw)
                .unwrap();
            let next = sc.realm.get_element(nexts, i);
            match sc.step(ih, next) {
                Ok(Some(v)) => {
                    sc.hold(v);
                    results.push(v);
                }
                Err(e) => {
                    sc.realm.set_element(fin, i, NanBox::boolean(true));
                    return Err(sc.zip_close_open_throw(iters, fin, e));
                }
                Ok(None) => {
                    // Remove this iterator from openIters.
                    sc.realm.set_element(fin, i, NanBox::boolean(true));
                    match mode {
                        0 => {
                            // shortest: close the remaining open iterators, finish.
                            sc.zip_close_open_normal(iters, fin)?;
                            return Ok(None);
                        }
                        2 => {
                            // strict: a later iterator finishing first is a mismatch.
                            if i != 0 {
                                let te = sc.type_error(
                                    "Iterator.zip strict mode: iterators have different lengths",
                                );
                                return Err(sc.zip_close_open_throw(iters, fin, te));
                            }
                            // The first finished: every other iterator must also be
                            // done on this step (IteratorStep, value not read).
                            for k in 1..count {
                                let kh = sc
                                    .realm
                                    .get_element(iters, k)
                                    .as_handle()
                                    .map(Handle::from_raw)
                                    .unwrap();
                                let knext = sc.realm.get_element(nexts, k);
                                match sc.iter_step_done(kh, knext) {
                                    Ok(true) => {
                                        sc.realm.set_element(fin, k, NanBox::boolean(true));
                                    }
                                    Ok(false) => {
                                        let te = sc.type_error(
                                            "Iterator.zip strict mode: iterators have different lengths",
                                        );
                                        return Err(sc.zip_close_open_throw(iters, fin, te));
                                    }
                                    Err(e) => {
                                        sc.realm.set_element(fin, k, NanBox::boolean(true));
                                        return Err(sc.zip_close_open_throw(iters, fin, e));
                                    }
                                }
                            }
                            return Ok(None);
                        }
                        _ => {
                            // longest: when the last live iterator finishes, we are
                            // done; otherwise this slot contributes its padding.
                            if (0..count).all(|j| sc.zip_fin(fin, j)) {
                                return Ok(None);
                            }
                            results.push(sc.realm.get_element(padding, i));
                        }
                    }
                }
            }
        }
        Ok(Some(sc.zip_finish_results(h, results)))
    }

    /// One `IteratorStep` (done-only, does not read `value`): returns whether the
    /// iterator is done. Used by strict-mode "all remaining are done" verification.
    fn iter_step_done(&mut self, it: Handle, next: NanBox) -> Result<bool, ExecError> {
        let res = self.call_with_this(next, NanBox::handle(it.to_raw()), &[])?;
        if !self.is_object_value(res) {
            return Err({
                let m = self.realm.iter_result_message(res);
                self.type_error(&m)
            });
        }
        let rh = Handle::from_raw(res.as_handle().unwrap());
        let done = self.read_member(rh, "done")?;
        Ok(self.realm.truthy(done))
    }

    /// Builds the yielded value from a step's per-iterator results: a fresh Array
    /// (`zip`) or a null-prototype object keyed by the recorded keys (`zipKeyed`).
    fn zip_finish_results(&mut self, h: Handle, results: Vec<NanBox>) -> NanBox {
        if let Some(keys) = self
            .realm
            .get_property(h, ZIP_KEYS)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        {
            let obj = self.realm.new_object_with_proto(None);
            for (i, v) in results.into_iter().enumerate() {
                let key = self.realm.get_element(keys, i);
                let name = self.member_key(key);
                self.realm.set_property(obj, &name, v);
            }
            NanBox::handle(obj.to_raw())
        } else {
            NanBox::handle(self.realm.new_array(results).to_raw())
        }
    }

    /// `%IteratorHelperPrototype%.return` for an `Iterator.zip`/`zipKeyed` result —
    /// closes every still-open underlying iterator (reverse order), under the
    /// shared reentrancy guard, and propagates the first thrown `return()`.
    pub(crate) fn iter_zip_return(&mut self, this: NanBox) -> Result<NanBox, ExecError> {
        if let Some(h) = this.as_handle().map(Handle::from_raw) {
            if self
                .realm
                .get_property(h, HELPER_RUNNING)
                .is_some_and(|v| self.realm.truthy(v))
            {
                return Err(self.type_error("Iterator Helper is already running"));
            }
            let already = self.realm.get_property(h, ZIP_DONE).is_some();
            if !already {
                self.realm
                    .set_hidden_property(h, ZIP_DONE, NanBox::boolean(true));
                let iters = self
                    .realm
                    .get_property(h, ZIP_ITERS)
                    .and_then(|v| v.as_handle())
                    .map(Handle::from_raw);
                let fin = self
                    .realm
                    .get_property(h, ZIP_FINISHED)
                    .and_then(|v| v.as_handle())
                    .map(Handle::from_raw);
                if let (Some(iters), Some(fin)) = (iters, fin) {
                    // Only a *started* (suspended-yield) generator closes as
                    // "executing" (reentrant next/return throw). A suspended-start
                    // generator is already "completed", so no running guard.
                    let started = self.realm.get_property(h, ZIP_STARTED).is_some();
                    if started {
                        self.realm
                            .set_hidden_property(h, HELPER_RUNNING, NanBox::boolean(true));
                    }
                    let r = self.zip_close_open_normal(iters, fin);
                    if started {
                        self.realm
                            .set_hidden_property(h, HELPER_RUNNING, NanBox::boolean(false));
                    }
                    r?;
                }
            }
        }
        Ok(self.iter_result(NanBox::undefined(), true))
    }

    /// `%ConcatIteratorPrototype%.return` — closes the active inner iterator (if
    /// any) and marks the concat result done.
    pub(crate) fn iter_concat_return(&mut self, this: NanBox) -> Result<NanBox, ExecError> {
        if let Some(h) = this.as_handle().map(Handle::from_raw) {
            // Reentrancy guard: closing the inner iterator invokes its `return`,
            // which may re-enter this `return` (the underlying generator is
            // "executing") — that is a TypeError.
            if self
                .realm
                .get_property(h, HELPER_RUNNING)
                .is_some_and(|v| self.realm.truthy(v))
            {
                return Err(self.type_error("Iterator Helper is already running"));
            }
            let already = self.realm.get_property(h, HELPER_DONE).is_some();
            self.mark_helper_done(h);
            if !already
                && let Some(inner) = self
                    .realm
                    .get_property(h, HELPER_INNER)
                    .and_then(|v| v.as_handle())
                    .map(Handle::from_raw)
            {
                self.realm
                    .set_hidden_property(h, HELPER_RUNNING, NanBox::boolean(true));
                let r = self.iterator_close(inner);
                self.realm
                    .set_hidden_property(h, HELPER_RUNNING, NanBox::boolean(false));
                r?;
            }
        }
        Ok(self.iter_result(NanBox::undefined(), true))
    }

    /// `%ConcatIteratorPrototype%.next` — advances through the queued iterables.
    pub(crate) fn iter_concat_next(&mut self, this: NanBox) -> Result<NanBox, ExecError> {
        // Reentrancy guard, as in `iter_helper_next` (state=executing → TypeError).
        let Some(h) = this.as_handle().map(Handle::from_raw) else {
            return self.iter_concat_next_body(this);
        };
        if self
            .realm
            .get_property(h, HELPER_RUNNING)
            .is_some_and(|v| self.realm.truthy(v))
        {
            return Err(self.type_error("Iterator Helper is already running"));
        }
        self.realm
            .set_hidden_property(h, HELPER_RUNNING, NanBox::boolean(true));
        let result = self.iter_concat_next_body(this);
        self.realm
            .set_hidden_property(h, HELPER_RUNNING, NanBox::boolean(false));
        result
    }

    fn iter_concat_next_body(&mut self, this: NanBox) -> Result<NanBox, ExecError> {
        let Some(h) = this.as_handle().map(Handle::from_raw) else {
            return Err(self.type_error("next called on non-object"));
        };
        if self.realm.get_property(h, HELPER_DONE).is_some() {
            return Ok(self.iter_result(NanBox::undefined(), true));
        }
        let arr = self
            .realm
            .get_property(h, HELPER_SOURCE)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw);
        let Some(arr) = arr else {
            return Ok(self.iter_result(NanBox::undefined(), true));
        };
        loop {
            // Drain the current inner iterator, if open.
            if let Some(inner) = self
                .realm
                .get_property(h, HELPER_INNER)
                .and_then(|v| v.as_handle())
                .map(Handle::from_raw)
            {
                let inner_next = self
                    .realm
                    .get_property(h, HELPER_INNER_NEXT)
                    .unwrap_or(NanBox::undefined());
                // (The concat result holds the inner iterator and its `next`;
                // both are rooted across the step, see `host_roots`.)
                let stepped = {
                    let mut sc =
                        self.root_scope(&[this, NanBox::handle(inner.to_raw()), inner_next]);
                    sc.step(inner, inner_next)
                };
                match stepped {
                    Ok(Some(v)) => return Ok(self.iter_result(v, false)),
                    Ok(None) => {
                        self.realm.delete_property(h, HELPER_INNER);
                    }
                    Err(e) => {
                        self.mark_helper_done(h);
                        return Err(e);
                    }
                }
            }
            // Open the next iterable in the queue.
            let idx = self
                .realm
                .get_property(h, HELPER_COUNTER)
                .and_then(|n| n.as_number())
                .unwrap_or(0.0) as usize;
            let len = self.realm.array_elements(arr).map_or(0, |e| e.len());
            if idx >= len {
                self.mark_helper_done(h);
                return Ok(self.iter_result(NanBox::undefined(), true));
            }
            self.realm
                .set_hidden_property(h, HELPER_COUNTER, NanBox::number((idx + 1) as f64));
            let src = self.realm.get_element(arr, idx);
            // Re-invoke the `@@iterator` method captured at `concat` time (do NOT
            // re-read `@@iterator` — its getter must fire only once). A stored
            // `undefined` means a built-in iterable drained directly.
            let method = self
                .realm
                .get_property(h, HELPER_METHODS)
                .and_then(|v| v.as_handle())
                .map(Handle::from_raw)
                .map(|ma| self.realm.get_element(ma, idx))
                .unwrap_or(NanBox::undefined());
            let ith = if method
                .as_handle()
                .is_some_and(|r| self.is_callable(Handle::from_raw(r)))
            {
                match self.call_with_this(method, src, &[]) {
                    Ok(it) if self.is_object_value(it) => {
                        it.as_handle().map(Handle::from_raw).unwrap()
                    }
                    Ok(_) => {
                        self.mark_helper_done(h);
                        return Err(
                            self.type_error("Iterator.concat: the iterator is not an object")
                        );
                    }
                    Err(e) => {
                        self.mark_helper_done(h);
                        return Err(e);
                    }
                }
            } else {
                match self.get_iter_object(src) {
                    Ok(ih) => ih,
                    Err(e) => {
                        self.mark_helper_done(h);
                        return Err(e);
                    }
                }
            };
            let inner_next = self.read_member(ith, "next")?;
            self.realm
                .set_hidden_property(h, HELPER_INNER, NanBox::handle(ith.to_raw()));
            self.realm
                .set_hidden_property(h, HELPER_INNER_NEXT, inner_next);
        }
    }

    /// `Array.fromAsync(asyncItems, mapFn?, thisArg?)` — the synchronous prefix.
    ///
    /// The spec runs the whole body as an async closure started by
    /// `AsyncFunctionStart`, so everything up to the *first* `Await` runs
    /// synchronously and the rest resumes from the microtask queue. That is what
    /// this function and [`Self::fa_resume`] are between them: here we run
    /// the prefix — validate `mapfn`, read `@@asyncIterator` (then `@@iterator`
    /// only if it is absent, each getter firing once), obtain the iterator,
    /// `Construct` the result — and take the loop up to its first `Await`;
    /// `fa_resume` takes each subsequent step off the queue.
    ///
    /// Driving the loop to completion here instead would settle `promise` before
    /// the caller ever sees it, and a caller is entitled to mutate the source
    /// before its own first `await` and have the rest of the iteration observe it.
    ///
    /// Anything thrown by the prefix propagates to the dispatch site, which
    /// rejects `promise` — `fromAsync` never throws synchronously.
    pub(crate) fn array_from_async_start(
        &mut self,
        items_box: NanBox,
        map_fn: NanBox,
        this_arg: NanBox,
        this_ctor: NanBox,
        promise: Handle,
    ) -> Result<(), ExecError> {
        let has_map = !matches!(map_fn.unpack(), Unpacked::Undefined);
        if has_map {
            self.require_callable(map_fn)?;
        }
        if matches!(items_box.unpack(), Unpacked::Undefined | Unpacked::Null) {
            return Err(self.type_error(
                "Array.fromAsync requires an array-like or iterable object, not null/undefined",
            ));
        }
        // ToObject(asyncItems): a primitive (Number/Boolean/String) is boxed so its
        // wrapper's inherited iterator methods and array-like indices are visible.
        let obj_box = self.coerce_to_object(items_box);
        let obj_h = obj_box.as_handle().map(Handle::from_raw);
        // A `C.fromAsync(...)` (subclass / constructor `this`) builds via `Construct`;
        // the default `%Array%` builds a plain dense array.
        let is_array_ctor =
            self.intrinsic_global("Array").and_then(|v| v.as_handle()) == this_ctor.as_handle();
        let use_ctor = self.is_constructor_value(this_ctor) && !is_array_ctor;

        // GetMethod(asyncItems, @@asyncIterator) is read **once**; @@iterator only if
        // it is absent. Whichever method is found is then *called once* to obtain the
        // iterator object, which is driven step-by-step below — so the symbol getters
        // fire exactly once each, matching the spec's observable `get` order.
        let iter: Option<(Handle, bool)> = if let Some(h) = obj_h {
            let sym = self.well_known_symbol("asyncIterator");
            let akey = self.member_key(sym);
            let async_m = self.read_member(h, &akey)?;
            let async_m = match async_m.unpack() {
                Unpacked::Undefined | Unpacked::Null => None,
                _ if self.is_callable_value(async_m) => Some(async_m),
                _ => {
                    return Err(
                        self.type_error("Array.fromAsync: @@asyncIterator is not a function")
                    );
                }
            };
            if let Some(am) = async_m {
                let it = self.call_with_this(am, obj_box, &[])?;
                let Some(ih) = it.as_handle().map(Handle::from_raw) else {
                    return Err(self.type_error("Array.fromAsync: async iterator is not an object"));
                };
                Some((ih, true))
            } else {
                // GetMethod(asyncItems, @@iterator): same non-callable → TypeError rule.
                let sync_m = match self.find_iterator_fn(h)? {
                    Some(f) if self.is_callable_value(f) => Some(f),
                    Some(f) if matches!(f.unpack(), Unpacked::Undefined | Unpacked::Null) => None,
                    None => None,
                    Some(_) => {
                        return Err(
                            self.type_error("Array.fromAsync: @@iterator is not a function")
                        );
                    }
                };
                if let Some(sm) = sync_m {
                    let it = self.call_with_this(sm, obj_box, &[])?;
                    let Some(ih) = it.as_handle().map(Handle::from_raw) else {
                        return Err(self.type_error("Array.fromAsync: iterator is not an object"));
                    };
                    Some((ih, false))
                } else {
                    None
                }
            }
        } else {
            None
        };

        // The loop state, held in an ordinary array so the two continuation
        // functions (which are `BoundNative`s over it) keep it alive and the GC
        // traces the handles in it for free.
        let mut slots = alloc::vec![NanBox::undefined(); FA_SLOTS];
        slots[FA_MAP] = map_fn;
        slots[FA_THIS] = this_arg;
        slots[FA_PROMISE] = NanBox::handle(promise.to_raw());

        if let Some((ih, is_async)) = iter {
            // Iterable path (3.h): `A` is `Construct`ed early with **no** arguments,
            // then populated element-by-element as the iterator is stepped.
            let a = if use_ctor {
                let t = self.construct(this_ctor, &[])?;
                let Some(th) = t.as_handle().map(Handle::from_raw) else {
                    return Err(
                        self.type_error("Array.fromAsync constructor did not return an object")
                    );
                };
                th
            } else {
                self.realm.new_array(Vec::new())
            };
            // `iteratorRecord.[[NextMethod]]` is read once and reused for every step.
            let next_fn = self.read_member(ih, "next")?;
            slots[FA_ITER] = NanBox::handle(ih.to_raw());
            slots[FA_NEXT] = next_fn;
            slots[FA_A] = NanBox::handle(a.to_raw());
            slots[FA_K] = NanBox::number(0.0);
            slots[FA_ASYNC] = NanBox::boolean(is_async);
            let s = self.realm.new_array(slots);
            self.fa_iter_step(s)
        } else {
            // Array-like path (3.i): ToLength(Get(O, "length")), then await Get(O, k).
            let len = if let Some(h) = obj_h {
                let len_val = self.read_member(h, "length")?;
                let len_num = self.coerce_to_number(len_val)?;
                let len_raw = self.realm.to_number(len_num);
                if len_raw > self.realm.limits.max_array_len as f64 {
                    let m = self.new_str("Invalid array length");
                    return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
                }
                if len_raw.is_nan() || len_raw <= 0.0 {
                    0
                } else {
                    len_raw as usize
                }
            } else {
                0
            };
            // For an array-like, `A` is `Construct`ed with the length argument.
            let a = if use_ctor {
                let t = self.construct(this_ctor, &[NanBox::number(len as f64)])?;
                let Some(th) = t.as_handle().map(Handle::from_raw) else {
                    return Err(
                        self.type_error("Array.fromAsync constructor did not return an object")
                    );
                };
                th
            } else {
                self.realm.new_array(Vec::new())
            };
            slots[FA_A] = NanBox::handle(a.to_raw());
            slots[FA_K] = NanBox::number(0.0);
            slots[FA_ASYNC] = NanBox::boolean(false);
            slots[FA_SRC] = obj_h.map_or_else(NanBox::undefined, |h| NanBox::handle(h.to_raw()));
            slots[FA_LEN] = NanBox::number(len as f64);
            let s = self.realm.new_array(slots);
            self.fa_like_step(s)
        }
    }

    /// Reads a slot of an `Array.fromAsync` loop state.
    fn fa(&self, s: Handle, slot: usize) -> NanBox {
        self.realm
            .array_elements(s)
            .and_then(|e| e.get(slot).copied())
            .unwrap_or_else(NanBox::undefined)
    }

    /// Reads a numeric slot of an `Array.fromAsync` loop state.
    fn fa_num(&self, s: Handle, slot: usize) -> f64 {
        self.realm.to_number(self.fa(s, slot))
    }

    /// `Await(value)`, resuming the loop at `stage`. The continuation pair is two
    /// `BoundNative`s over the state, so the reaction the promise holds is what
    /// keeps the whole activation alive.
    fn fa_await(&mut self, s: Handle, value: NanBox, stage: f64) {
        self.realm.set_element(s, FA_STAGE, NanBox::number(stage));
        // `Await`'s own `PromiseResolve` is observable (`Get(x, "constructor")`)
        // and can complete abruptly; there is no caller left to catch it, so it
        // rejects the `fromAsync` promise like any other abrupt completion.
        let p = match self.promise_resolve_checked(value) {
            Ok(p) => p,
            Err(ExecError::Throw(e)) => {
                self.fa_reject(s, e);
                return;
            }
            Err(_) => {
                let m = self.new_str("Array.fromAsync internal error");
                let e = self.make_error(N_TYPE_ERROR, Some(m));
                self.fa_reject(s, e);
                return;
            }
        };
        let on_f = self.realm.new_bound_native(N_FROM_ASYNC_STEP, s);
        let on_r = self.realm.new_bound_native(N_FROM_ASYNC_THROW, s);
        self.register_then(
            p,
            NanBox::handle(on_f.to_raw()),
            NanBox::handle(on_r.to_raw()),
            false,
        );
    }

    /// Rejects the `Array.fromAsync` promise with `reason`.
    fn fa_reject(&mut self, s: Handle, reason: NanBox) {
        if let Some(p) = self.fa(s, FA_PROMISE).as_handle().map(Handle::from_raw) {
            self.settle(p, reason, false);
        }
    }

    /// Resumes an `Array.fromAsync` loop from the microtask queue: `rejected` says
    /// which of the two continuation functions the promise called. Never propagates
    /// a throw — there is no caller left to catch one, so every abrupt completion
    /// becomes a rejection of the `fromAsync` promise.
    pub(crate) fn fa_resume(&mut self, s: Handle, incoming: NanBox, rejected: bool) {
        let stage = self.fa_num(s, FA_STAGE);
        // The awaited `return()` of a close settled, either way: the original
        // abrupt completion wins.
        if stage == FA_STAGE_CLOSE {
            let err = self.fa(s, FA_ERR);
            self.fa_reject(s, err);
            return;
        }
        if rejected {
            // A rejected `mapfn` result is AsyncIteratorClose. A `next()` that
            // rejects has already ended the iteration, and is not closed (a
            // sync iterator's rejected value was closed by the async-from-sync
            // wrapper's `closeOnRejection`).
            if stage == FA_STAGE_MAPPED {
                self.fa_close_then_reject(s, incoming);
            } else {
                self.fa_reject(s, incoming);
            }
            return;
        }
        let r = match stage {
            FA_STAGE_NEXT_RESULT => self.fa_after_next(s, incoming),
            FA_STAGE_MAPPED => self.fa_place(s, incoming),
            FA_STAGE_LIKE_VALUE => self.fa_like_after_value(s, incoming),
            _ => self.fa_like_place(s, incoming),
        };
        if let Err(ExecError::Throw(e)) = r {
            self.fa_reject(s, e);
        }
    }

    /// `IteratorStep`: call `next()` — a sync iterator's through
    /// %AsyncFromSyncIteratorPrototype%.next — and await the promise of the
    /// result record before its `done`/`value` are read.
    fn fa_iter_step(&mut self, s: Handle) -> Result<(), ExecError> {
        let k = self.fa_num(s, FA_K);
        if k > GEN_CAP as f64 {
            if let Some(ih) = self.fa(s, FA_ITER).as_handle().map(Handle::from_raw) {
                let is_async = self.realm.truthy(self.fa(s, FA_ASYNC));
                self.close_from_async_iter(ih, is_async);
            }
            return Err(self.type_error("iterator did not terminate"));
        }
        let iter = self.fa(s, FA_ITER);
        let next_fn = self.fa(s, FA_NEXT);
        let ih = Handle::from_raw(iter.as_handle().expect("an iterator object"));
        // The loop state (which holds everything else: the iterator, `next`,
        // the result array and promise) is rooted across the step, so the
        // generator body it resumes may collect (see `host_roots`).
        let mut sc = self.root_scope(&[NanBox::handle(s.to_raw())]);
        let res = if sc.realm.truthy(sc.fa(s, FA_ASYNC)) {
            sc.next_result(ih, next_fn, &[])?
        } else {
            NanBox::handle(sc.async_from_sync_next_pub(ih, next_fn)?.to_raw())
        };
        sc.fa_await(s, res, FA_STAGE_NEXT_RESULT);
        Ok(())
    }

    /// The iterator result record is in hand: stop on `done`, else take its
    /// value (already awaited by the async-from-sync wrapper for a sync one).
    fn fa_after_next(&mut self, s: Handle, res: NanBox) -> Result<(), ExecError> {
        if !self.is_object_value(res) {
            return Err({
                let m = self.realm.iter_result_message(res);
                self.type_error(&m)
            });
        }
        let rh = Handle::from_raw(res.as_handle().expect("checked object"));
        let done = self.read_member(rh, "done")?;
        if self.realm.truthy(done) {
            return self.fa_finish(s, self.fa_num(s, FA_K));
        }
        let value = self.read_member(rh, "value")?;
        self.fa_after_value(s, value)
    }

    /// The element value is in hand: apply `mapfn` (awaiting its result) or place
    /// the value directly.
    fn fa_after_value(&mut self, s: Handle, value: NanBox) -> Result<(), ExecError> {
        let map_fn = self.fa(s, FA_MAP);
        if matches!(map_fn.unpack(), Unpacked::Undefined) {
            return self.fa_place(s, value);
        }
        let this_arg = self.fa(s, FA_THIS);
        let k = self.fa_num(s, FA_K);
        // (The state is rooted across the call: an allocating mapfn may
        // collect, see `host_roots`.)
        let mut sc = self.root_scope(&[NanBox::handle(s.to_raw())]);
        // A throwing mapfn closes the iterator (`return()`) and rejects with the
        // original error; the close's own completion is discarded.
        match sc.call_cb(map_fn, this_arg, &[value, NanBox::number(k)]) {
            Ok(m) => {
                sc.fa_await(s, m, FA_STAGE_MAPPED);
                Ok(())
            }
            Err(ExecError::Throw(e)) => {
                sc.fa_close_then_reject(s, e);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// `CreateDataPropertyOrThrow(A, k, value)`, then round the loop again.
    fn fa_place(&mut self, s: Handle, value: NanBox) -> Result<(), ExecError> {
        let k = self.fa_num(s, FA_K);
        let a = Handle::from_raw(self.fa(s, FA_A).as_handle().expect("result object"));
        match self.create_data_property_or_throw(a, k as usize, value) {
            Ok(_) => {}
            Err(ExecError::Throw(e)) => {
                self.fa_close_then_reject(s, e);
                return Ok(());
            }
            Err(e) => return Err(e),
        }
        self.realm.set_element(s, FA_K, NanBox::number(k + 1.0));
        self.fa_iter_step(s)
    }

    /// Array-like path: `Get(arrayLike, k)` then await it.
    fn fa_like_step(&mut self, s: Handle) -> Result<(), ExecError> {
        let k = self.fa_num(s, FA_K);
        let len = self.fa_num(s, FA_LEN);
        if k >= len {
            return self.fa_finish(s, len);
        }
        let src = Handle::from_raw(self.fa(s, FA_SRC).as_handle().expect("array-like source"));
        let v = self.read_member(src, &alloc::format!("{k}"))?;
        self.fa_await(s, v, FA_STAGE_LIKE_VALUE);
        Ok(())
    }

    /// Array-like path: apply `mapfn` (awaiting its result) or place the value.
    fn fa_like_after_value(&mut self, s: Handle, value: NanBox) -> Result<(), ExecError> {
        let map_fn = self.fa(s, FA_MAP);
        if matches!(map_fn.unpack(), Unpacked::Undefined) {
            return self.fa_like_place(s, value);
        }
        let this_arg = self.fa(s, FA_THIS);
        let k = self.fa_num(s, FA_K);
        let mut sc = self.root_scope(&[NanBox::handle(s.to_raw())]);
        let m = sc.call_cb(map_fn, this_arg, &[value, NanBox::number(k)])?;
        sc.fa_await(s, m, FA_STAGE_LIKE_MAPPED);
        Ok(())
    }

    /// Array-like path: `CreateDataPropertyOrThrow(A, k, value)`, then continue.
    fn fa_like_place(&mut self, s: Handle, value: NanBox) -> Result<(), ExecError> {
        let k = self.fa_num(s, FA_K);
        let a = Handle::from_raw(self.fa(s, FA_A).as_handle().expect("result object"));
        self.create_data_property_or_throw(a, k as usize, value)?;
        self.realm.set_element(s, FA_K, NanBox::number(k + 1.0));
        self.fa_like_step(s)
    }

    /// `Set(A, "length", len, true)` and fulfill the `fromAsync` promise with `A`.
    fn fa_finish(&mut self, s: Handle, len: f64) -> Result<(), ExecError> {
        let a = Handle::from_raw(self.fa(s, FA_A).as_handle().expect("result object"));
        self.set_length_or_throw(a, len as usize)?;
        if let Some(p) = self.fa(s, FA_PROMISE).as_handle().map(Handle::from_raw) {
            self.resolve_with(p, NanBox::handle(a.to_raw()));
        }
        Ok(())
    }

    /// `Set(A, "length", n, true)` for an `Array.from`/`Array.fromAsync` result:
    /// the *throwing* form of `[[Set]]`, so a non-writable / getter-only / absent
    /// `length` on a custom `this`-value's instance is a `TypeError` regardless of
    /// the strictness of the calling code.
    pub(crate) fn set_length_or_throw(&mut self, th: Handle, len: usize) -> Result<(), ExecError> {
        let key = self.new_str("length");
        let saved = self.strict;
        self.strict = true;
        let r = self.assign_member_value(th, key, NanBox::number(len as f64));
        self.strict = saved;
        r
    }

    /// AsyncIteratorClose of an `Array.fromAsync` iterator under the throw
    /// `err` (a throwing or rejected mapFn, a failed element define), then the
    /// rejection with `err`: `return()` — a sync iterator's through
    /// %AsyncFromSyncIteratorPrototype%.return — is called and its result
    /// awaited first (stage [`FA_STAGE_CLOSE`]). Any error from the close is
    /// discarded; the original completion takes precedence. The array-like path
    /// has no iterator and rejects at once.
    fn fa_close_then_reject(&mut self, s: Handle, err: NanBox) {
        let Some(ih) = self.fa(s, FA_ITER).as_handle().map(Handle::from_raw) else {
            self.fa_reject(s, err);
            return;
        };
        let pending = if self.realm.truthy(self.fa(s, FA_ASYNC)) {
            match self.read_member(ih, "return") {
                Ok(ret) if !ret.is_undefined() && !ret.is_null() => self
                    .call_with_this(ret, NanBox::handle(ih.to_raw()), &[])
                    .ok(),
                _ => None,
            }
        } else {
            self.async_from_sync_resume(ih, false, None)
                .ok()
                .map(|p| NanBox::handle(p.to_raw()))
        };
        match pending {
            Some(r) => {
                self.realm.set_element(s, FA_ERR, err);
                self.fa_await(s, r, FA_STAGE_CLOSE);
            }
            None => self.fa_reject(s, err),
        }
    }

    /// Closes an `Array.fromAsync` iterator that ran past its cap: invokes
    /// `return()` and, for an async iterator, awaits the returned promise. Any
    /// error from the close is discarded — the original completion takes
    /// precedence.
    fn close_from_async_iter(&mut self, ih: Handle, is_async: bool) {
        let Ok(ret) = self.read_member(ih, "return") else {
            return;
        };
        if ret.is_undefined() || ret.is_null() {
            return;
        }
        if let Ok(r) = self.call_with_this(ret, NanBox::handle(ih.to_raw()), &[])
            && is_async
        {
            let _ = self.await_value(r);
        }
    }

    /// Drains an **already-obtained** iterator object (the result of calling
    /// `source[@@iterator]()`) to the `Vec` of its values, propagating a throwing
    /// `next` / `next().value` (`IteratorStep` / `IteratorValue`). A generator
    /// iterator drains from its value buffer. Unlike [`Self::iterate_values`], this
    /// does *not* re-read `@@iterator` — the caller has already invoked it (so a
    /// `GetMethod`/`@@iterator`-getter side effect is observed exactly once, as
    /// `TypedArray.from`/`Array.from` require).
    pub(crate) fn drain_iterator_values(
        &mut self,
        iterator: NanBox,
        keep: &[NanBox],
    ) -> Result<Vec<NanBox>, ExecError> {
        let Some(ih) = iterator.as_handle().map(Handle::from_raw) else {
            return Err(self.type_error("iterator is not an object"));
        };
        // A generator iterator (its `next` is a built-in, not a readable property)
        // is drained directly from its buffer.
        if self.realm.get_property(ih, GEN_BUF).is_some() {
            return self.iterate_values(iterator);
        }
        // `GetIteratorFromMethod` reads `next` **once** (`iteratorRecord.[[NextMethod]]`)
        // and reuses it for every `IteratorStep` — re-reading it per step would rerun a
        // `next` *accessor* (which may hand back a fresh, self-resetting iterator each
        // read, i.e. never terminate).
        let next_fn = self.read_member(ih, "next")?;
        // The iterator record, what the caller holds (`keep`) and the values
        // drained so far are rooted across each step (see `host_roots`).
        let mut sc = self.root_scope(keep);
        sc.hold(iterator);
        sc.hold(next_fn);
        let base = sc.held_mark();
        while let Some(v) = sc.step(ih, next_fn)? {
            sc.hold(v);
            if sc.held_mark() - base > GEN_CAP {
                return Err(sc.type_error("iterator did not terminate"));
            }
        }
        Ok(sc.take_held(base))
    }

    /// `GroupBy(items, callbackfn, keyCoercion)`'s iteration (ECMA-262 7.3.35):
    /// each value `items` yields with its group key — `Ok` the property key
    /// (`property_keys`: `ToPropertyKey` of the callback's result) or `Err`
    /// the value itself (a `Map` key, `-0` made `+0`) — in order. The items
    /// are stepped one at a time, so a callback (or key coercion) that throws
    /// stops the iteration and closes the iterator (`IteratorClose`) instead
    /// of the remaining values being drawn first.
    #[allow(clippy::type_complexity)]
    pub(crate) fn group_by_pairs(
        &mut self,
        items: NanBox,
        cb: NanBox,
        property_keys: bool,
    ) -> Result<Vec<(Result<String, NanBox>, NanBox)>, ExecError> {
        let mut pairs = Vec::new();
        // (Called from a root scope holding `item`: `call_cb` lets an
        // allocating callback collect, see `host_roots`.)
        let key_of = |this: &mut Self, item: NanBox, k: usize| {
            let key = this.call_cb(cb, NanBox::undefined(), &[item, NanBox::number(k as f64)])?;
            if property_keys {
                return this.coerce_property_key(key).map(Ok);
            }
            let key = if key.as_number() == Some(0.0) {
                NanBox::number(0.0)
            } else {
                key
            };
            Ok(Err(key))
        };
        let Some(it) = self.for_of_get_iterator_ext(items, true)? else {
            // A built-in iterable without a stepping iterator here (a string, a
            // generator): its values, then the callback over each, every value
            // and (value) key rooted across the calls.
            let vals = self.iterate_values(items)?;
            let mut sc = self.root_scope(&[items, cb]);
            for v in &vals {
                sc.hold(*v);
            }
            for (k, item) in vals.into_iter().enumerate() {
                let key = key_of(&mut sc, item, k)?;
                if let Err(v) = key {
                    sc.hold(v);
                }
                pairs.push((key, item));
            }
            return Ok(pairs);
        };
        let next = self.read_member(it, "next")?;
        // The source, the callback, the iterator record and every item and
        // (value) key gathered are rooted across each step (see `host_roots`).
        let mut sc = self.root_scope(&[items, cb, NanBox::handle(it.to_raw()), next]);
        let mut k = 0usize;
        while let Some(item) = sc.step(it, next)? {
            sc.hold(item);
            match key_of(&mut sc, item, k) {
                Ok(key) => {
                    if let Err(v) = key {
                        sc.hold(v);
                    }
                    pairs.push((key, item));
                }
                Err(e) => {
                    let _ = sc.iterator_close(it);
                    return Err(e);
                }
            }
            k += 1;
        }
        Ok(pairs)
    }

    pub(crate) fn iterate_values(&mut self, v: NanBox) -> Result<Vec<NanBox>, ExecError> {
        self.iterate_values_in(v, None)
    }

    /// [`Self::iterate_values`] for a caller that holds `keep` (and nothing
    /// else unrooted) across it: a custom iterable is stepped under a root
    /// scope, so the generator body or VM `next` it resumes may collect (see
    /// `host_roots`).
    pub(crate) fn iterate_values_keep(
        &mut self,
        v: NanBox,
        keep: &[NanBox],
    ) -> Result<Vec<NanBox>, ExecError> {
        self.iterate_values_in(v, Some(keep))
    }

    fn iterate_values_in(
        &mut self,
        v: NanBox,
        keep: Option<&[NanBox]>,
    ) -> Result<Vec<NanBox>, ExecError> {
        let Some(h) = v.as_handle().map(Handle::from_raw) else {
            return Err(self.not_iterable(v));
        };
        // A `String` wrapper object iterates its characters (a `Number`/`Boolean`
        // wrapper is not iterable — falls through to the error).
        if let Some(prim) = self.realm.get_property(h, PRIM_WRAP)
            && let Some(ph) = prim.as_handle().map(Handle::from_raw)
            && self.realm.is_string_handle(ph)
        {
            return self.iterate_values_in(prim, keep);
        }
        if let Some(mut elems) = self.realm.elements_vec(h) {
            // The %ArrayIteratorPrototype% `next` does `Get(array, index)`, so a
            // hole is *not* the internal sentinel: the read walks the prototype
            // chain, and `Array.prototype[1] = 'y'` makes `[ , ][1]` yield `'y'`.
            // Only holes take the (rare) chain lookup; dense elements are kept.
            let mut holes: Vec<usize> = Vec::new();
            for (i, e) in elems.iter_mut().enumerate() {
                if e.is_hole() {
                    *e = NanBox::undefined();
                    holes.push(i);
                }
            }
            for i in holes {
                elems[i] = self.read_member(h, &alloc::format!("{i}"))?;
            }
            return Ok(elems);
        }
        if let Some(bytes) = self.realm.string_bytes(h) {
            // `for…of` yields one string per Unicode code point; a lone surrogate
            // is a single item (its own one-unit string).
            let mut out = Vec::new();
            for cp in crate::wtf8::code_points(&bytes) {
                if cp < 256 {
                    out.push(NanBox::handle(self.realm.unit_string(cp as u16).to_raw()));
                    continue;
                }
                let mut buf = Vec::new();
                crate::wtf8::encode_code_point(cp, &mut buf);
                out.push(self.new_str_bytes(buf));
            }
            return Ok(out);
        }
        // `Map`/`Set` iterate their entries; `WeakMap`/`WeakSet` are not iterable
        // (they fall through to the not-iterable TypeError below).
        if !self.realm.collection_is_weak(h)
            && let Some(entries) = self.realm.collection_entries(h)
        {
            if self.realm.collection_is_set(h) == Some(true) {
                return Ok(entries.iter().map(|(k, _)| *k).collect());
            }
            let mut out = Vec::with_capacity(entries.len());
            for (k, v) in entries {
                out.push(NanBox::handle(
                    self.realm.new_array(alloc::vec![k, v]).to_raw(),
                ));
            }
            return Ok(out);
        }
        // A generator iterator: its remaining buffered values.
        if let Some(buf) = self
            .realm
            .get_property(h, GEN_BUF)
            .and_then(|b| b.as_handle())
            .map(Handle::from_raw)
        {
            let idx = self
                .realm
                .get_property(h, GEN_IDX)
                .and_then(|n| n.as_number())
                .unwrap_or(0.0) as usize;
            let elems = self
                .realm
                .array_elements(buf)
                .map(<[_]>::to_vec)
                .unwrap_or_default();
            let len = elems.len();
            let result: Vec<NanBox> = elems.into_iter().skip(idx).collect();
            // Draining the iterator (for-of/spread) consumes it: advance to the end so a
            // later `.next()` reports `{ done: true }` rather than restarting.
            self.realm
                .set_property(h, GEN_IDX, NanBox::number(len as f64));
            return Ok(result);
        }
        // A custom iterable: call `obj[Symbol.iterator]()` and drain `.next()`.
        // The method may be an own/inherited property (anywhere on the prototype
        // chain) or a class method whose computed key is `Symbol.iterator`
        // (`class C { *[Symbol.iterator]() {…} }`).
        let iter_fn = self.find_iterator_fn(h)?;
        if let Some(f) = iter_fn
            && f.as_handle()
                .is_some_and(|raw| self.is_callable(Handle::from_raw(raw)))
        {
            let iterator = self.call_with_this(f, v, &[])?;
            let Some(ih) = iterator.as_handle().map(Handle::from_raw) else {
                // GetIterator: a `[Symbol.iterator]()` result that is not an Object
                // is a TypeError (so `e instanceof TypeError` holds).
                return Err(self.type_error("iterator is not an object"));
            };
            // A generator iterator (its `next` is a built-in method, not a
            // readable property) is drained directly from its buffer.
            if self.realm.get_property(ih, GEN_BUF).is_some() {
                return self.iterate_values(iterator);
            }
            if let Some(keep) = keep {
                // (`next` is re-read each step, as below.)
                let mut sc = self.root_scope(keep);
                sc.hold(v);
                sc.hold(iterator);
                let base = sc.held_mark();
                loop {
                    let next_fn = sc.read_member(ih, "next")?;
                    let Some(value) = sc.step(ih, next_fn)? else {
                        break;
                    };
                    sc.hold(value);
                    if sc.held_mark() - base > GEN_CAP {
                        return Err(sc.type_error("iterator did not terminate"));
                    }
                }
                return Ok(sc.take_held(base));
            }
            let mut out = Vec::new();
            loop {
                let next_fn = self.read_member(ih, "next")?;
                let res = self.call_with_this(next_fn, iterator, &[])?;
                if !self.is_object_value(res) {
                    return Err({
                        let m = self.realm.iter_result_message(res);
                        self.type_error(&m)
                    });
                }
                let rh = Handle::from_raw(res.as_handle().unwrap());
                let done = self.read_member(rh, "done")?;
                if self.realm.truthy(done) {
                    break;
                }
                out.push(self.read_member(rh, "value")?);
                if out.len() > GEN_CAP {
                    return Err(self.type_error("iterator did not terminate"));
                }
            }
            return Ok(out);
        }
        Err(self.not_iterable(v))
    }

    /// Resolves an object's `[Symbol.iterator]` method (`GetMethod`), looking up
    /// the property through the *entire* prototype chain — so an iterable whose
    /// `Symbol.iterator` is inherited (`Object.create(iterable)`, a subclass of
    /// `Iterator`, a class instance whose method lives on its prototype) is found.
    /// Falls back to the class-method scan for class instances whose computed
    /// `[Symbol.iterator]` method is not yet materialized as a prototype property.
    /// Returns `None` only when no iterator method exists anywhere on the chain.
    pub(crate) fn find_iterator_fn(
        &mut self,
        h: crate::heap::Handle,
    ) -> Result<Option<NanBox>, ExecError> {
        self.find_iterator_fn_recv(h, NanBox::handle(h.to_raw()))
    }

    /// As [`Self::find_iterator_fn`], but performs the `[[Get]]` with an explicit
    /// **receiver**. `GetMethod(V, @@iterator)` is `GetV(V, P)` =
    /// `ToObject(V).[[Get]](P, V)`: when `V` is a primitive (a number/boolean
    /// boxed into `h`), an inherited strict accessor must still see the *primitive*
    /// as its `this`, not the throwaway wrapper.
    pub(crate) fn find_iterator_fn_recv(
        &mut self,
        h: crate::heap::Handle,
        receiver: NanBox,
    ) -> Result<Option<NanBox>, ExecError> {
        // A string primitive: `%String.prototype%`'s chain, through a
        // validated lookup memo (a data property found there is what the
        // ordinary [[Get]] finds; anything else takes it below).
        if receiver.as_handle() == Some(h.to_raw())
            && !self.realm.in_created_realm
            && self.realm.is_string_handle(h)
            && self.realm.typeof_is_string(h)
            && let Some(start) = self.realm.string_proto_intrinsic
        {
            let key = self.iterator_symbol_key();
            let cache = &mut self.str_iter_site;
            let hit = match self.realm.method_site_get_prim(start, &key, cache) {
                Some(v) => Some(v),
                None => self.realm.method_site_fill_prim(start, &key, cache),
            };
            if let Some(v) = hit {
                return Ok(
                    (!matches!(v.unpack(), Unpacked::Undefined | Unpacked::Null)).then_some(v),
                );
            }
        }
        let iter_sym = self.well_known_symbol("iterator");
        let iter_key = self.member_key(iter_sym);
        // Both walk the prototype chain (and fire inherited accessors), so an
        // inherited `Symbol.iterator` resolves here. `read_member` is the ordinary
        // path (it also covers the exotic String/primitive cells); the explicit
        // receiver is only needed when it differs from the object being read.
        let fn_val = if receiver.as_handle() == Some(h.to_raw()) {
            self.read_member(h, &iter_key)?
        } else {
            self.get_with_receiver(h, &iter_key, receiver)?
        };
        if !matches!(fn_val.unpack(), Unpacked::Undefined | Unpacked::Null) {
            return Ok(Some(fn_val));
        }
        Ok(None)
    }

    /// The storage key of `@@iterator` in this realm, memoized.
    pub(crate) fn iterator_symbol_key(&mut self) -> alloc::rc::Rc<str> {
        let rp = core::ptr::from_ref::<Realm>(&self.realm) as usize;
        match &self.iter_symbol_key {
            Some((p, k)) if *p == rp => alloc::rc::Rc::clone(k),
            _ => {
                let sym = self.well_known_symbol("iterator");
                let k: alloc::rc::Rc<str> = self.member_key(sym).into();
                self.iter_symbol_key = Some((rp, alloc::rc::Rc::clone(&k)));
                k
            }
        }
    }

    /// The keys iterated by `for-in`: object property names or array indices,
    /// as strings.
    pub(crate) fn iterate_keys(&mut self, v: NanBox) -> Vec<NanBox> {
        let Some(h) = v.as_handle().map(Handle::from_raw) else {
            return Vec::new();
        };
        // A proxy with no `ownKeys` trap (the trap case is handled by the caller)
        // enumerates its target's keys.
        let h = self.proxy_key_target(h);
        // `for-in` enumerates own enumerable keys, then enumerable keys inherited
        // through the prototype chain — each name only once, own keys first.
        let mut seen = alloc::collections::BTreeSet::new();
        let mut out = Vec::new();
        let mut cur = Some(h);
        while let Some(c) = cur {
            self.for_in_own_ordinary(c, &mut seen, &mut out);
            cur = self.realm.object_proto(c);
        }
        out
    }

    /// Whether `obj`'s prototype chain (itself included) holds a Proxy, read
    /// without running code.
    pub(crate) fn chain_has_proxy(&self, obj: Handle) -> bool {
        let mut probe = Some(obj);
        while let Some(c) = probe {
            if self.realm.proxy_at(c).is_some() {
                return true;
            }
            probe = self.realm.object_proto(c);
        }
        false
    }

    /// `for-in` keys of `obj` when its prototype chain holds a Proxy: each proxy
    /// is asked through its traps (`ownKeys`, then `getOwnPropertyDescriptor` per
    /// String key, then `getPrototypeOf` to continue the walk, as in the
    /// informative EnumerateObjectProperties of 14.7.5.9), each ordinary object
    /// as in [`Self::iterate_keys`]. `None` when the chain has no proxy.
    ///
    /// Audit-safe (`crate::realm::host_roots`): inside an audited segment the
    /// traps may collect. What the walk holds across them is rooted until the
    /// segment closes — each object of the chain (a trap may unlink the next
    /// one) and each key a trap returned (a later trap may empty the list it
    /// came in) — or is a string the segment made itself (pinned).
    pub(crate) fn for_in_keys_through_proxies(
        &mut self,
        obj: Handle,
    ) -> Result<Option<Vec<NanBox>>, ExecError> {
        if !self.chain_has_proxy(obj) {
            return Ok(None);
        }
        let mut seen = alloc::collections::BTreeSet::new();
        let mut out = Vec::new();
        let mut cur = Some(obj);
        // Bounded: a proxy's `getPrototypeOf` may hand back an endless chain.
        let mut steps = 0usize;
        while let Some(c) = cur {
            steps += 1;
            if steps > 100_000 {
                break;
            }
            self.audit_hold(NanBox::handle(c.to_raw()));
            if self.realm.proxy_at(c).is_none() {
                self.for_in_own_ordinary(c, &mut seen, &mut out);
                cur = self.realm.object_proto(c);
                continue;
            }
            let keys = self.own_property_keys_values(c)?;
            for &k in &keys {
                self.audit_hold(k);
            }
            for k in keys {
                let Some(name) = k
                    .as_handle()
                    .map(Handle::from_raw)
                    .and_then(|kh| self.realm.string_key(kh))
                else {
                    continue;
                };
                let desc = self.descriptor_of(c, &name)?;
                let Some(dh) = desc.as_handle().map(Handle::from_raw) else {
                    continue;
                };
                if seen.insert(name.clone()) {
                    let enumerable = self
                        .realm
                        .get_property(dh, "enumerable")
                        .is_some_and(|v| self.realm.truthy(v));
                    if enumerable {
                        out.push(k);
                    }
                }
            }
            cur = self.get_proto_of(c)?.as_handle().map(Handle::from_raw);
        }
        Ok(Some(out))
    }

    /// The object a `for-in` over `obj` (whose chain holds a proxy) tests each key
    /// against with the compiled `key in live`: an internal proxy, never visible
    /// to the program, whose `has` is [`Self::for_in_key_live`] over `obj`. Its
    /// target is an empty object, so the `has` invariants have nothing to check.
    pub(crate) fn for_in_liveness(&mut self, obj: Handle) -> NanBox {
        let target = self.realm.new_object_with_proto(None);
        let handler = self.realm.new_object_with_proto(None);
        let has = self.realm.new_bound_native(N_FOR_IN_LIVE, obj);
        self.realm
            .set_property(handler, "has", NanBox::handle(has.to_raw()));
        NanBox::handle(self.realm.new_proxy(target, handler).to_raw())
    }

    /// Whether the `for-in` key `key` still names a property of `start` or its
    /// chain ("a property that is deleted before it has been processed is
    /// ignored", 14.7.5.9), asked by `[[GetOwnProperty]]` and `[[GetPrototypeOf]]`,
    /// the operations enumeration is defined over, and never by a `has` trap.
    /// Audit-safe as [`Self::for_in_keys_through_proxies`] is.
    pub(crate) fn for_in_key_live(
        &mut self,
        start: Handle,
        key: NanBox,
    ) -> Result<NanBox, ExecError> {
        let name = self.member_key(key);
        let mut cur = Some(start);
        // Bounded as the key walk is: a proxy may hand back an endless chain.
        let mut steps = 0usize;
        while let Some(c) = cur {
            steps += 1;
            if steps > 100_000 {
                break;
            }
            // (Held across the traps when audited: one may unlink it.)
            self.audit_hold(NanBox::handle(c.to_raw()));
            if !matches!(self.descriptor_of(c, &name)?.unpack(), Unpacked::Undefined) {
                return Ok(NanBox::boolean(true));
            }
            cur = self.get_proto_of(c)?.as_handle().map(Handle::from_raw);
        }
        Ok(NanBox::boolean(false))
    }

    /// One ordinary object's share of a `for-in` walk: its enumerable own String
    /// keys not yet `seen` go to `out`, and every own key (enumerable or not)
    /// joins `seen`, shadowing a same-named property further down the chain.
    fn for_in_own_ordinary(
        &mut self,
        c: Handle,
        seen: &mut alloc::collections::BTreeSet<String>,
        out: &mut Vec<NanBox>,
    ) {
        // An array's own keys lead with its integer indices (a VM closure's backing
        // cells are not enumerable) — on a prototype as much as on the receiver.
        if !self.realm.is_vm_function(c)
            && let Some(indices) = self.realm.array_enumerable_indices(c)
        {
            for i in indices {
                let k = alloc::format!("{i}");
                if seen.insert(k.clone()) {
                    out.push(self.new_str(&k));
                }
            }
        }
        // A String object's own enumerable keys are its indices `"0".."length-1"`
        // (`length` is non-enumerable), so `for (k in "abc")` yields "0","1","2".
        if let Some(slen) = self.string_index_count(c) {
            for i in 0..slen {
                let k = alloc::format!("{i}");
                if seen.insert(k.clone()) {
                    out.push(self.new_str(&k));
                }
            }
        }
        // Plain objects keep keys in the cell; arrays/functions keep named
        // properties in their auxiliary object. Enumerable own keys are the
        // ones emitted (in property order).
        let enumerable = self
            .realm
            .object_keys(c)
            .unwrap_or_else(|| self.realm.aux_named_keys_after_indices(c));
        for k in enumerable {
            if seen.insert(k.clone()) {
                out.push(self.new_key_str(&k));
            }
        }
        // *Every* own key (including the non-enumerable ones) shadows a
        // same-named property further down the prototype chain, regardless of
        // its enumerability: a non-enumerable own `prop` hides an enumerable
        // inherited `prop`. Add the full own-key set to `seen` so those
        // inherited names are not re-emitted.
        let mut all = self.realm.object_all_keys(c);
        if all.is_empty() {
            all = self.realm.aux_all_keys(c);
        }
        for k in all {
            // Symbol/internal (NUL-prefixed) slots never participate in the
            // string-key `for-in` namespace.
            if !crate::realm::is_internal_key(&k) {
                seen.insert(k);
            }
        }
        // An exotic object's synthesized own keys shadow too: an array's or a
        // String object's `length`, a function's `length`/`name`, a RegExp's
        // `lastIndex` (none is stored as a cell key). A typed array has only
        // its indices, already seen.
        if self.realm.array_elements(c).is_some() || self.string_index_count(c).is_some() {
            seen.insert(String::from("length"));
        } else if !self.realm.is_object_cell(c)
            && self.realm.typed_len(c).is_none()
            && let Some(names) = self.realm.own_property_names(c)
        {
            seen.extend(names);
        }
    }

    /// `GetIterator` step `GetMethod(obj, @@iterator)` for an *array* — the one
    /// built-in iterable that exposes a real, deletable `Symbol.iterator` method
    /// (the array-destructuring/spread fast path would otherwise iterate its
    /// backing store directly). Throws a `TypeError` when that method has been
    /// deleted or replaced by a non-callable (`delete Array.prototype[Symbol.iterator]`).
    /// Strings, Maps, and Sets iterate via engine special-casing (no readable
    /// `Symbol.iterator` property) and are left to the regular machinery.
    pub(crate) fn require_iterator_method(&mut self, v: NanBox) -> Result<(), ExecError> {
        let Some(h) = v.as_handle().map(Handle::from_raw) else {
            return Ok(());
        };
        if self.realm.array_elements(h).is_none() {
            return Ok(());
        }
        let callable = self
            .find_iterator_fn(h)?
            .and_then(|f| f.as_handle().map(Handle::from_raw))
            .is_some_and(|r| self.is_callable(r));
        if !callable {
            return Err(self.not_iterable(v));
        }
        Ok(())
    }

    /// Obtains a *user* iterable's iterator object (calling `[Symbol.iterator]`
    /// once), for the lazy `for-of` path. Returns `None` for built-in iterables
    /// (arrays/strings/Maps/Sets) and generator values, which `iterate_values`
    /// drains eagerly, and for non-iterables.
    pub(crate) fn for_of_get_iterator(&mut self, v: NanBox) -> Result<Option<Handle>, ExecError> {
        self.for_of_get_iterator_ext(v, false)
    }

    /// As [`Self::for_of_get_iterator`], but when `array_live` is set a plain array
    /// with the intrinsic `[Symbol.iterator]` returns a **live** `%ArrayIterator%`
    /// (re-reads `length` and `Get`s each element per step) instead of `None` — so a
    /// `for…of` observes `push`/`pop`/getter side effects mid-iteration, matching
    /// `CreateArrayIterator`. Destructuring/spread callers pass `false` and keep the
    /// eager snapshot path.
    pub(crate) fn for_of_get_iterator_ext(
        &mut self,
        v: NanBox,
        array_live: bool,
    ) -> Result<Option<Handle>, ExecError> {
        let Some(h) = v.as_handle().map(Handle::from_raw) else {
            return Ok(None);
        };
        // A non-weak Map/Set gets a **live** iterator so `for-of` observes a
        // mutation mid-iteration (a Set yields values; a Map yields entries). A
        // weak collection is not iterable — fall through to the TypeError path.
        if !self.realm.collection_is_weak(h) && self.realm.collection_entries(h).is_some() {
            let is_set = self.realm.collection_is_set(h) == Some(true);
            let tag = if is_set {
                "Set Iterator"
            } else {
                "Map Iterator"
            };
            let kind = if is_set { 1 } else { 2 };
            let it = self.make_live_collection_iterator(h, kind, tag);
            return Ok(it.as_handle().map(Handle::from_raw));
        }
        // A typed array gets a **live** iterator (values), so `for-of` observes a
        // resizable-buffer resize or element write mid-iteration.
        if self.realm.typed_kind(h).is_some() {
            let it = self.make_live_typed_iterator(h, 1);
            return Ok(it.as_handle().map(Handle::from_raw));
        }
        // A real array takes the fast path (direct backing-store read) *only* when
        // its `[Symbol.iterator]` is still the intrinsic `Array.prototype.values`.
        // A user override (`Array.prototype[Symbol.iterator] = function* …` or a
        // per-instance one) must go through the iterator protocol, per spec.
        if self.realm.array_elements(h).is_some() {
            let resolved = self.find_iterator_fn(h)?;
            let default_iter = self
                .realm
                .array_proto_intrinsic()
                .and_then(|p| self.realm.get_property(p, "values"));
            let is_default = matches!((resolved, default_iter), (Some(r), Some(d))
                if r.as_handle().is_some() && r.as_handle() == d.as_handle());
            if is_default {
                if array_live {
                    let it = self.make_live_array_iterator(h, 1);
                    return Ok(it.as_handle().map(Handle::from_raw));
                }
                return Ok(None);
            }
            if let Some(f) = resolved
                && f.as_handle()
                    .map(Handle::from_raw)
                    .is_some_and(|fh| self.is_callable(fh))
            {
                let iterator = self.call_with_this(f, v, &[])?;
                // `GetIterator` step 4: a non-Object result is a TypeError. A
                // string / symbol / BigInt is heap-backed but not an Object, so
                // test `is_object_value`, not a bare `as_handle`.
                if !self.is_object_value(iterator) {
                    return Err(self.type_error("iterator is not an object"));
                }
                return match iterator.as_handle().map(Handle::from_raw) {
                    Some(ih) => Ok(Some(ih)),
                    None => Err(self.type_error("iterator is not an object")),
                };
            }
            return Ok(None);
        }
        // An `arguments` object is array-like with `%Array.prototype.values%` as
        // its `@@iterator`. Give `for…of` a **live** `%ArrayIterator%` (like a real
        // array) so each step re-reads `length` and `Get`s the element through the
        // mapped `[[Get]]` — observing a mid-loop element mutation or a
        // mapped-parameter write. A user `@@iterator` override falls through to the
        // generic protocol path below.
        if array_live && self.realm.get_property(h, ARGS_MARKER).is_some() {
            let resolved = self.find_iterator_fn(h)?;
            let default_iter = self
                .realm
                .array_proto_intrinsic()
                .and_then(|p| self.realm.get_property(p, "values"));
            let is_default = matches!((resolved, default_iter), (Some(r), Some(d))
                if r.as_handle().is_some() && r.as_handle() == d.as_handle());
            if is_default {
                let it = self.make_live_array_iterator(h, 1);
                return Ok(it.as_handle().map(Handle::from_raw));
            }
        }
        if self.realm.is_string_handle(h)
            || self.realm.collection_entries(h).is_some()
            || self.realm.get_property(h, GEN_BUF).is_some()
        {
            return Ok(None);
        }
        let Some(f) = self.find_iterator_fn(h)? else {
            return Ok(None);
        };
        if !f
            .as_handle()
            .is_some_and(|r| self.is_callable(Handle::from_raw(r)))
        {
            return Ok(None);
        }
        let iterator = self.call_with_this(f, v, &[])?;
        // `GetIterator` step 4: a non-Object result is a TypeError — including a
        // string / symbol / BigInt, which are heap-backed here but not Objects.
        if !self.is_object_value(iterator) {
            return Err(self.type_error("iterator is not an object"));
        }
        match iterator.as_handle().map(Handle::from_raw) {
            Some(ih) => Ok(Some(ih)),
            None => Err(self.type_error("iterator is not an object")),
        }
    }

    /// `IteratorClose`: invoke the iterator's `return()` method (if any) on an early
    /// exit, so the iterator can release resources. Errors from `return()` propagate.
    ///
    /// Per spec, when closing on a *normal* completion (this method's `?` callers),
    /// a `return` that is present but whose call yields a non-Object result must throw
    /// a `TypeError`. Error-completion callers discard this via `let _ = ...`, matching
    /// the spec rule that the original throw takes precedence over `IteratorClose`.
    pub(crate) fn iterator_close(&mut self, ih: Handle) -> Result<(), ExecError> {
        let ret = self.read_member(ih, "return")?;
        // `GetMethod` treats `undefined`/`null` as an absent method: nothing to close.
        if ret.is_undefined() || ret.is_null() {
            return Ok(());
        }
        if !ret
            .as_handle()
            .is_some_and(|r| self.is_callable(Handle::from_raw(r)))
        {
            return Err(self.type_error("iterator return is not a function"));
        }
        let result = self.call_with_this(ret, NanBox::handle(ih.to_raw()), &[])?;
        if result.as_handle().is_none() {
            return Err(self.type_error("iterator return must return an object"));
        }
        Ok(())
    }
}

/// One step of a **live** Set/Map iterator `h` over `coll` (the body of its
/// `next()` without the result object): the value, or `None` once done.
fn collection_iter_step(realm: &mut Realm, h: Handle, coll: Handle) -> Option<NanBox> {
    let state = realm
        .get_property(h, GEN_CSTATE)
        .and_then(|v| v.as_handle())
        .map(Handle::from_raw)?;
    collection_iter_yield(realm, state, coll)
}

/// The body of [`collection_iter_step`] once the cursor `state` is found.
fn collection_iter_yield(realm: &mut Realm, state: Handle, coll: Handle) -> Option<NanBox> {
    if crate::realm::coll_step_lean_enabled() {
        let (kind, k, v, is_set) = realm.collection_iter_advance_kv(state, coll)?;
        return Some(match kind {
            0 => k,
            2 => NanBox::handle(realm.new_array(alloc::vec![k, v]).to_raw()),
            _ if is_set => k,
            _ => v,
        });
    }
    let (kind, k, v) = realm.collection_iter_advance(state, coll)?;
    Some(match kind {
        0 => k,                                                           // keys
        2 => NanBox::handle(realm.new_array(alloc::vec![k, v]).to_raw()), // entries: [key, value]
        _ if realm.collection_is_set(coll) == Some(true) => k, // values (a Set yields its element)
        _ => v,
    })
}

/// The hidden keys of a live Set/Map iterator (`make_live_collection_iterator`),
/// in [`Realm::coll_iter_layout`] slot order.
const COLL_ITER_KEYS: [&str; 2] = [GEN_COLL, GEN_CSTATE];

/// The hidden keys of a snapshot-buffer iterator (`make_builtin_iterator`),
/// in [`Realm::buf_iter_layout`] slot order.
const BUF_ITER_KEYS: [&str; 3] = [GEN_BUF, GEN_IDX, GEN_RET];

/// The hidden keys of a live Array Iterator (`make_live_array_iterator`), in
/// [`Realm::arr_iter_layout`] slot order.
const ARR_ITER_KEYS: [&str; 3] = [GEN_ARR, GEN_KIND, GEN_IDX];

/// A live Array Iterator's step over the real array `arr` (`kind` 0 keys,
/// 1 values, 2 entries) at cursor `idx`, as `live_array_iter_step` takes it
/// when the element read is an own data slot: `Some(Some(value))`, or
/// `Some(None)` at the end (`idx` reached the live length). `None` (nothing
/// done) when the step is the host's: an array-like, or an element whose
/// `Get` is not the slot (a hole, an index with attributes or an accessor).
fn array_iter_value(
    realm: &mut Realm,
    arr: Handle,
    kind: u8,
    idx: usize,
) -> Option<Option<NanBox>> {
    let len = realm.array_length(arr)?;
    if idx >= len {
        return Some(None);
    }
    let elem = |realm: &Realm| {
        if realm.array_has_index_side_table(arr) {
            return None;
        }
        realm
            .array_elements(arr)
            .and_then(|a| a.get(idx).copied())
            .filter(|v| !v.is_hole())
    };
    Some(Some(match kind {
        0 => NanBox::number(idx as f64),
        2 => {
            let e = elem(realm)?;
            NanBox::handle(
                realm
                    .new_array(alloc::vec![NanBox::number(idx as f64), e])
                    .to_raw(),
            )
        }
        _ => elem(realm)?,
    }))
}

/// [`array_iter_value`]'s step applied to the iterator `h`: the cursor
/// advanced, or the iterator marked done.
fn array_iter_apply(realm: &mut Realm, h: Handle, step: Option<NanBox>, idx: usize) {
    match step {
        Some(_) => realm.set_hidden_property(h, GEN_IDX, NanBox::number((idx + 1) as f64)),
        None => realm.set_hidden_property(h, GEN_DONE, NanBox::boolean(true)),
    };
}

/// `realm_builtin_iter_step` for an iterator `h` with one of the realm's
/// learned layouts (`hidden_layout`): a live Set/Map iterator, or a
/// snapshot-buffer iterator (whose layout also proves that none of the keys
/// selecting another kind of iterator is present). The same reads and writes
/// as [`collection_iter_step`] / [`buffer_iter_step`], by slot instead of by
/// name. `None` when `h` has neither layout.
fn builtin_iter_step_by_slot(realm: &mut Realm, h: Handle) -> Option<Option<NanBox>> {
    if let Some(layout) = &realm.coll_iter_layout
        && let Some([coll, state]) = layout.read(realm, h)
    {
        let coll = Handle::from_raw(coll.as_handle()?);
        let state = state.as_handle().map(Handle::from_raw);
        return Some(state.and_then(|state| collection_iter_yield(realm, state, coll)));
    }
    if let Some(layout) = realm.str_iter_layout.take() {
        let r = layout.read(realm, h).map(|[s, idx]| {
            let idx = idx.as_number().unwrap_or(0.0) as usize;
            let (v, next) = string_code_point_at(realm, s, idx)?;
            layout.write(realm, h, 1, NanBox::number(next as f64));
            Some(v)
        });
        realm.str_iter_layout = Some(layout);
        if r.is_some() {
            return r;
        }
    }
    if let Some(layout) = realm.arr_iter_layout.take() {
        let r = layout.read(realm, h).and_then(|[arr, kind, idx]| {
            let arr = Handle::from_raw(arr.as_handle()?);
            let kind = kind.as_number().unwrap_or(0.0) as u8;
            let idx = idx.as_number().unwrap_or(0.0) as usize;
            let step = array_iter_value(realm, arr, kind, idx)?;
            match step {
                Some(_) => layout.write(realm, h, 2, NanBox::number((idx + 1) as f64)),
                None => array_iter_apply(realm, h, None, idx),
            }
            Some(step)
        });
        realm.arr_iter_layout = Some(layout);
        if r.is_some() {
            return r;
        }
    }
    let layout = realm.buf_iter_layout.take()?;
    let r = layout.read(realm, h).and_then(|[buf, idx, _ret]| {
        let buf = Handle::from_raw(buf.as_handle()?);
        let idx = idx.as_number().unwrap_or(0.0) as usize;
        let len = realm.array_length(buf).unwrap_or(0);
        Some(if idx < len {
            let v = realm.get_element(buf, idx);
            layout.write(realm, h, 1, NanBox::number((idx + 1) as f64));
            Some(v)
        } else {
            if idx == len {
                layout.write(realm, h, 1, NanBox::number((idx + 1) as f64));
            }
            // Done (the `return` value matters only to a `next()` call's
            // result object, which this step does not build).
            None
        })
    });
    realm.buf_iter_layout = Some(layout);
    r
}

/// [`realm_builtin_iter_step`] for a live Map/Set `entries` iterator, without
/// the `[key, value]` array: `Some(Some((key, value)))`, `Some(None)` once
/// done, or `None` (nothing changed) when `it` is not such an iterator with
/// the shared built-in `next`.
pub(crate) fn realm_builtin_entry_step(
    realm: &mut Realm,
    next: NanBox,
    it: NanBox,
) -> Option<Option<(NanBox, NanBox)>> {
    if !builtin_iter_next(realm, next) {
        return None;
    }
    let h = Handle::from_raw(it.as_handle()?);
    if !realm.is_ordinary_get_cell(h) {
        return None;
    }
    // The same state `realm_builtin_iter_step` reads: by slot in the learned
    // layout, else by name (a live collection iterator is the first kind
    // `gen_iter_next` tries).
    let (coll, state) = match realm
        .coll_iter_layout
        .as_ref()
        .and_then(|l| l.read(realm, h))
    {
        Some([coll, state]) => (coll, state),
        None => {
            let coll = realm.get_property(h, GEN_COLL)?;
            let state = realm
                .get_property(h, GEN_CSTATE)
                .unwrap_or(NanBox::undefined());
            if realm.coll_iter_layout.is_none() {
                realm.set_coll_iter_layout(HiddenLayout::learn(realm, h, COLL_ITER_KEYS, &[]));
            }
            (coll, state)
        }
    };
    let coll = Handle::from_raw(coll.as_handle()?);
    let Some(state) = state.as_handle().map(Handle::from_raw) else {
        return Some(None);
    };
    // Only an `entries` iterator (kind 2) yields pairs.
    if realm
        .array_elements(state)?
        .first()
        .and_then(|k| k.as_number())
        != Some(2.0)
    {
        return None;
    }
    Some(
        realm
            .collection_iter_advance(state, coll)
            .map(|(_, k, v)| (k, v)),
    )
}

/// The hidden keys of a lazy String Iterator (`make_string_iterator`), in
/// [`Realm::str_iter_layout`] slot order.
const STR_ITER_KEYS: [&str; 2] = [GEN_STR, GEN_IDX];

/// The code point of the string `s` at WTF-8 byte offset `idx` as a fresh
/// one-code-point string, and the offset past it; `None` at (or past) the end.
fn string_code_point_at(realm: &mut Realm, s: NanBox, idx: usize) -> Option<(NanBox, usize)> {
    let sh = Handle::from_raw(s.as_handle()?);
    let rope = realm.string_rope(sh)?;
    let flat;
    let bytes = match rope.as_leaf_bytes() {
        Some(b) => b,
        None => {
            flat = rope.materialize_bytes();
            &flat[..]
        }
    };
    if idx >= bytes.len() {
        return None;
    }
    let (cp, n) = crate::wtf8::decode_code_point(bytes, idx);
    // A Latin-1 code point is one UTF-16 unit: the realm's interned string.
    let v = if cp < 256 {
        NanBox::handle(realm.unit_string(cp as u16).to_raw())
    } else {
        let one = crate::rope::Rope::from_bytes(&bytes[idx..idx + n]);
        NanBox::handle(realm.new_string_from_rope(one).to_raw())
    };
    Some((v, idx + n))
}

/// One step of a lazy String Iterator `h` over the string `s` (the body of
/// its `next()` without the result object): the next code point, or `None`
/// once done. The string is immutable, so a finished iterator stays finished.
fn string_iter_step(realm: &mut Realm, h: Handle, s: NanBox) -> Option<NanBox> {
    let idx = realm
        .get_property(h, GEN_IDX)
        .and_then(|n| n.as_number())
        .unwrap_or(0.0) as usize;
    let (v, next) = string_code_point_at(realm, s, idx)?;
    realm.set_hidden_property(h, GEN_IDX, NanBox::number(next as f64));
    Some(v)
}

/// One step of a snapshot-buffer iterator `h` over `buf` (a built-in
/// iterator made by `make_builtin_iterator`, or an eager generator): the value
/// and whether it is done, surfacing the `return` value once at the end.
fn buffer_iter_step(realm: &mut Realm, h: Handle, buf: Handle) -> (NanBox, bool) {
    let idx = realm
        .get_property(h, GEN_IDX)
        .and_then(|n| n.as_number())
        .unwrap_or(0.0) as usize;
    // Read the one element, never a copy of the whole buffer: cloning it
    // per step made every built-in iterator O(n) per `next()`, so driving one
    // to completion was O(n²) (`Array.from("x".repeat(80000))` took 891 ms
    // against node's ~0, while the eager `[...s]` path was 3 ms).
    let len = realm.array_length(buf).unwrap_or(0);
    match (idx < len).then(|| realm.get_element(buf, idx)) {
        Some(v) => {
            realm.set_hidden_property(h, GEN_IDX, NanBox::number((idx + 1) as f64));
            (v, false)
        }
        None => {
            let v = if idx == len {
                realm.set_hidden_property(h, GEN_IDX, NanBox::number((idx + 1) as f64));
                realm
                    .get_property(h, GEN_RET)
                    .unwrap_or(NanBox::undefined())
            } else {
                NanBox::undefined()
            };
            (v, true)
        }
    }
}

/// `next()` of the built-in iterator `it` when its next method is the shared
/// `%XIteratorPrototype%.next` native ([`Interp::gen_iter_next`]) and the step
/// needs only the realm — a live Set/Map iterator or a snapshot buffer — as the
/// bytecode VM's `IteratorStep` without the `{ value, done }` object:
/// `Some(Some(value))`, `Some(None)` once done, or `None` when the step needs
/// the interpreter (any other kind of iterator).
/// [`Interp::live_typed_iter_next`]'s step of the keys or values typed-array
/// iterator `h` over `ta`, on the realm alone (no result object): `Some(None)`
/// once done. `None` -- leaving the step to the host -- for an entries
/// iterator (its pair is the host's to build), a detached or out-of-bounds
/// view (the host's TypeError), or with `KATAAN_TYPED_ITER_FAST=0`.
fn typed_iter_step(realm: &mut Realm, h: Handle, ta: Handle) -> Option<Option<NanBox>> {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("KATAAN_TYPED_ITER_FAST").is_none_or(|v| v != "0"))
        {
            return None;
        }
    }
    if realm.get_property(h, GEN_DONE).is_some() {
        return Some(None);
    }
    let kind = realm
        .get_property(h, GEN_KIND)
        .and_then(|n| n.as_number())
        .unwrap_or(0.0) as u8;
    if kind == 2 {
        return None;
    }
    let detached = realm
        .typed_array_object(ta)
        .is_some_and(|b| realm.get_property(b, ARRAY_BUFFER_DETACHED).is_some());
    if detached || realm.typed_array_out_of_bounds(ta) {
        return None;
    }
    let idx = realm
        .get_property(h, GEN_IDX)
        .and_then(|n| n.as_number())
        .unwrap_or(0.0) as usize;
    let len = realm.typed_len(ta).unwrap_or(0);
    if idx >= len {
        realm.set_hidden_property(h, GEN_DONE, NanBox::boolean(true));
        return Some(None);
    }
    realm.set_hidden_property(h, GEN_IDX, NanBox::number((idx + 1) as f64));
    Some(Some(if kind == 0 {
        NanBox::number(idx as f64)
    } else {
        realm.typed_get(ta, idx).unwrap_or_else(NanBox::undefined)
    }))
}

/// Whether `next` is the shared built-in iterator `next`
/// (`N_GEN_ITER_NEXT`): the value `Realm::coll_iter_next` last confirmed,
/// else checked (and then remembered).
#[inline]
pub(crate) fn builtin_iter_next(realm: &mut Realm, next: NanBox) -> bool {
    let bits = next.to_bits();
    if bits == realm.coll_iter_next && bits != 0 {
        return true;
    }
    let Some(nh) = next.as_handle() else {
        return false;
    };
    if realm.native_at(Handle::from_raw(nh)) != Some(N_GEN_ITER_NEXT) {
        return false;
    }
    if crate::realm::coll_step_lean_enabled() {
        realm.coll_iter_next = bits;
    }
    true
}

/// [`realm_builtin_iter_step`] for an iterator `it` whose `next` was just
/// found to be the shared built-in one: when it is a live Set/Map iterator
/// in the learned layout, its step (`Some(None)` once done), with no other
/// kind tried first; `None` (nothing changed) otherwise.
#[inline]
pub(crate) fn coll_iter_step_lean(realm: &mut Realm, it: NanBox) -> Option<Option<NanBox>> {
    let h = Handle::from_raw(it.as_handle()?);
    // (The layout's read is of a `Cell::Object`: an ordinary `[[Get]]`
    // cell, as `realm_builtin_iter_step` requires.)
    let [coll, state] = realm.coll_iter_layout.as_ref()?.read(realm, h)?;
    let coll = Handle::from_raw(coll.as_handle()?);
    let Some(state) = state.as_handle().map(Handle::from_raw) else {
        return Some(None);
    };
    let Some((kind, k, v, is_set)) = realm.collection_iter_advance_kv(state, coll) else {
        return Some(None);
    };
    Some(Some(match kind {
        0 => k,
        2 => NanBox::handle(realm.new_array(alloc::vec![k, v]).to_raw()),
        _ if is_set => k,
        _ => v,
    }))
}

/// The state of a RegExp String Iterator `it` (`matchAll`'s) in the
/// realm's learned layout — its matcher, subject and flag bits — when its
/// `next` is the running realm's built-in one: what the host's step of it
/// (`VmHost::rsi_step`) reads. `None` for anything else.
#[inline]
pub(crate) fn rsi_state(realm: &Realm, it: NanBox, next: NanBox) -> Option<[NanBox; 3]> {
    let layout = realm.rsi_layout.as_ref()?;
    let state = layout.peek(realm, Handle::from_raw(it.as_handle()?))?;
    let nh = Handle::from_raw(next.as_handle()?);
    (realm.native_at(nh) == Some(N_GEN_ITER_NEXT) && realm.is_running_realm_fn(nh)).then_some(state)
}

pub(crate) fn realm_builtin_iter_step(
    realm: &mut Realm,
    next: NanBox,
    it: NanBox,
) -> Option<Option<NanBox>> {
    if !builtin_iter_next(realm, next) {
        return None;
    }
    if crate::realm::coll_step_lean_enabled()
        && let Some(step) = coll_iter_step_lean(realm, it)
    {
        return Some(step);
    }
    let h = Handle::from_raw(it.as_handle()?);
    if !realm.is_ordinary_get_cell(h) {
        return None;
    }
    // A RegExp String Iterator's step runs RegExpExec, the interpreter's.
    if realm
        .rsi_layout
        .as_ref()
        .is_some_and(|l| l.peek(realm, h).is_some())
    {
        return None;
    }
    // A built-in iterator in a learned layout: its state by slot.
    if let Some(step) = builtin_iter_step_by_slot(realm, h) {
        return Some(step);
    }
    // The same dispatch order as `gen_iter_next`.
    if let Some(coll) = realm
        .get_property(h, GEN_COLL)
        .and_then(|v| v.as_handle())
        .map(Handle::from_raw)
    {
        let step = collection_iter_step(realm, h, coll);
        if realm.coll_iter_layout.is_none() {
            realm.set_coll_iter_layout(HiddenLayout::learn(realm, h, COLL_ITER_KEYS, &[]));
        }
        return Some(step);
    }
    if let Some(ta) = realm
        .get_property(h, GEN_TA)
        .and_then(|v| v.as_handle())
        .map(Handle::from_raw)
    {
        return typed_iter_step(realm, h, ta);
    }
    if let Some(arr) = realm.get_property(h, GEN_ARR) {
        // A live Array Iterator (as `live_array_iter_step`), when its step
        // reads nothing but the array's own slots.
        if realm.get_property(h, GEN_DONE).is_some() {
            return Some(None);
        }
        let arr = Handle::from_raw(arr.as_handle()?);
        let kind = realm
            .get_property(h, GEN_KIND)
            .and_then(|n| n.as_number())
            .unwrap_or(0.0) as u8;
        let idx = realm
            .get_property(h, GEN_IDX)
            .and_then(|n| n.as_number())
            .unwrap_or(0.0) as usize;
        let step = array_iter_value(realm, arr, kind, idx)?;
        array_iter_apply(realm, h, step, idx);
        if step.is_some() && realm.arr_iter_layout.is_none() {
            realm.arr_iter_layout = HiddenLayout::learn(
                realm,
                h,
                ARR_ITER_KEYS,
                &[GEN_COLL, GEN_TA, GEN_DONE, RSI_MATCHER, GEN_STR, GEN_BUF],
            );
        }
        return Some(step);
    }
    if realm.get_property(h, RSI_MATCHER).is_some() {
        return None;
    }
    if let Some(s) = realm.get_property(h, GEN_STR) {
        let step = string_iter_step(realm, h, s);
        if realm.str_iter_layout.is_none() {
            realm.str_iter_layout =
                HiddenLayout::learn(realm, h, STR_ITER_KEYS, &[GEN_COLL, GEN_BUF]);
        }
        return Some(step);
    }
    let buf = realm
        .get_property(h, GEN_BUF)
        .and_then(|b| b.as_handle())
        .map(Handle::from_raw)?;
    let (v, done) = buffer_iter_step(realm, h, buf);
    if realm.buf_iter_layout.is_none() {
        realm.buf_iter_layout = HiddenLayout::learn(
            realm,
            h,
            BUF_ITER_KEYS,
            &[GEN_COLL, GEN_TA, GEN_ARR, RSI_MATCHER],
        );
    }
    Some((!done).then_some(v))
}
