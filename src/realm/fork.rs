//! Forking a realm: an exact, independent copy of an initialized realm — the
//! realm half of the **realm boot template** (`ROADMAP.md` §2.3, see
//! `Interp::new_with_limits`).
//!
//! The copy keeps every heap slot at its index (and generation), so every
//! handle the source holds — in its own fields, in the interpreter's, in the
//! global scope — names the same object in the copy. Immutable shared parts
//! (shapes, rope nodes) are shared; mutable state is copied; per-realm caches
//! start empty, exactly as in a freshly made realm, and refill on use.
//!
//! Every field is listed (no `..`): a field added to [`Realm`] does not
//! compile here until someone decides whether a fork copies it.

use super::Realm;
use crate::cell::Cell;

impl Realm {
    /// An independent copy of this realm for a new runtime with `limits`
    /// (see the module docs), or `None` when it holds something no copy may
    /// share: an incremental marking in progress, embedder native state, a
    /// cell [`Cell::try_clone`] refuses, compiled-code literal tables, a
    /// running VM.
    // Every field is copied the same way, `Copy` or not, so the list reads
    // uniformly.
    #[allow(clippy::clone_on_copy)]
    pub(crate) fn fork(&self, limits: crate::limits::Limits) -> Option<Realm> {
        if self.incremental.is_some()
            || !self.host_native_state.is_empty()
            || !self.lit_cells.is_empty()
            || !self.host_persistent.is_empty()
            || !self.jit_shadow_roots.is_empty()
            || self.vm_total_depth != 0
        {
            return None;
        }
        let heap = self.heap.try_clone_with(Cell::try_clone)?;
        let fresh = Realm::with_limits(limits);
        Some(Realm {
            heap,
            root_shape: self.root_shape.clone(),
            builtin_fn_shape: self.builtin_fn_shape.clone(),
            vm_fn_proto_shapes: self.vm_fn_proto_shapes.clone(),
            hidden_slot_shape: self.hidden_slot_shape.clone(),
            owed_fn_protos: self.owed_fn_protos.clone(),
            owed_fn_protos_old: self.owed_fn_protos_old.clone(),
            weak: self.weak.clone(),
            owed_fn_props: self.owed_fn_props.clone(),
            iter_result_shape: self.iter_result_shape.clone(),
            gen_shapes: self.gen_shapes.clone(),
            args_shapes: self.args_shapes.clone(),
            args_cells_attached: self.args_cells_attached.clone(),
            atoms: self.atoms.clone(),
            incremental: fresh.incremental,
            jit_marking: self.jit_marking.clone(),
            jit_array_proto_default: self.jit_array_proto_default.clone(),
            jit_vmfn_plain: self.jit_vmfn_plain.clone(),
            jit_vmfn_realm: self.jit_vmfn_realm.clone(),
            jit_default_proto: self.jit_default_proto.clone(),
            next_symbol_id: self.next_symbol_id.clone(),
            symbols_by_id: self.symbols_by_id.clone(),
            gc_side_log: self.gc_side_log.clone(),
            gc_symbol_log: self.gc_symbol_log.clone(),
            gc_side_walk_all: self.gc_side_walk_all.clone(),
            fn_protos: self.fn_protos.clone(),
            fn_ctor: self.fn_ctor.clone(),
            aux_props: self.aux_props.clone(),
            fn_source: self.fn_source.clone(),
            frozen_arrays: self.frozen_arrays.clone(),
            sealed_arrays: self.sealed_arrays.clone(),
            non_extensible_arrays: self.non_extensible_arrays.clone(),
            length_tracking_views: self.length_tracking_views.clone(),
            shared_tracking: self.shared_tracking,
            host_exotic: self.host_exotic.clone(),
            watched_cells: self.watched_cells.clone(),
            nonwritable_array_lengths: self.nonwritable_array_lengths.clone(),
            proto_index_accessor_dirty: self.proto_index_accessor_dirty.clone(),
            chain_index_free_memo: fresh.chain_index_free_memo,
            typed_length_memo: fresh.typed_length_memo,
            typed_len_protos: self.typed_len_protos.clone(),
            typed_len_tainted: self.typed_len_tainted.clone(),
            jit_typed_len_stamp: self.jit_typed_len_stamp.clone(),
            no_then_stamp: self.no_then_stamp.clone(),
            regex_subject_units: fresh.regex_subject_units,
            unit_strings: self.unit_strings.clone(),
            unit_bits: self.unit_bits.clone(),
            type_name_strings: self.type_name_strings.clone(),
            unit_cursor: fresh.unit_cursor,
            slice_cursor: fresh.slice_cursor,
            tree_slice: fresh.tree_slice,
            cell_swaps: self.cell_swaps.clone(),
            for_in_cache: fresh.for_in_cache,
            method_names: fresh.method_names,
            key_memo: fresh.key_memo,
            sym_memo: fresh.sym_memo,
            key_memo_entries: fresh.key_memo_entries,
            key_text: fresh.key_text,
            key_text_entries: fresh.key_text_entries,
            #[cfg(feature = "regex")]
            regex_programs: fresh.regex_programs,
            number_ropes: fresh.number_ropes,
            literal_ropes: fresh.literal_ropes,
            lit_cells: fresh.lit_cells,
            lit_cells_prune: fresh.lit_cells_prune,
            key_ropes: fresh.key_ropes,
            key_strings: fresh.key_strings,
            key_strings_next: fresh.key_strings_next,
            dict_key_strings: fresh.dict_key_strings,
            merge_plans: fresh.merge_plans,
            rest_plans: fresh.rest_plans,
            assign_memo: fresh.assign_memo,
            len_cache: fresh.len_cache,
            coll_iter_layout: self.coll_iter_layout.clone(),
            coll_iter_next: self.coll_iter_next.clone(),
            coll_iter_shape: self.coll_iter_shape.clone(),
            coll_iter_slots: self.coll_iter_slots.clone(),
            buf_iter_layout: self.buf_iter_layout.clone(),
            str_iter_layout: self.str_iter_layout.clone(),
            rsi_layout: self.rsi_layout.clone(),
            #[cfg(feature = "regex")]
            groups_shapes: self.groups_shapes.clone(),
            arr_iter_layout: self.arr_iter_layout.clone(),
            bound_fn_layout: self.bound_fn_layout.clone(),
            iter_helper_fn_layout: self.iter_helper_fn_layout.clone(),
            iter_helper_lim_layout: self.iter_helper_lim_layout.clone(),
            chain_lookups: fresh.chain_lookups,
            sparse_array_lengths: self.sparse_array_lengths.clone(),
            default_object_proto: self.default_object_proto.clone(),
            main_object_proto: self.main_object_proto.clone(),
            native_protos: self.native_protos.clone(),
            callable_null_protos: self.callable_null_protos.clone(),
            vm_fn_default_proto: self.vm_fn_default_proto.clone(),
            regexp_default_proto: self.regexp_default_proto.clone(),
            regexp_literal_plain: self.regexp_literal_plain.clone(),
            regexp_literal_memo: fresh.regexp_literal_memo,
            regexp_literal_next: fresh.regexp_literal_next,
            regexp_lend_pool: self.regexp_lend_pool.clone(),
            regexp_proof_mirror: fresh.regexp_proof_mirror,
            regexp_proof_mirror_realm: self.regexp_proof_mirror_realm,
            promise_default_proto: self.promise_default_proto.clone(),
            coll_default: self.coll_default.clone(),
            hidden_memo: fresh.hidden_memo,
            inst_memo: fresh.inst_memo,
            native_class_tags: self.native_class_tags.clone(),
            typed_array_intrinsic: self.typed_array_intrinsic.clone(),
            array_buffer_proto_intrinsic: self.array_buffer_proto_intrinsic.clone(),
            function_proto_intrinsic: self.function_proto_intrinsic.clone(),
            jit_function_proto: self.jit_function_proto.clone(),
            has_instance_key: self.has_instance_key.clone(),
            to_primitive_key: self.to_primitive_key.clone(),
            vm_fn_meta: self.vm_fn_meta.clone(),
            vm_fn_meta_old: self.vm_fn_meta_old.clone(),
            vm_fn_source: self.vm_fn_source.clone(),
            // (Parallel to `vm_fn_meta`: the same function ids.)
            vm_fn_pos: self.vm_fn_pos.clone(),
            vm_total_depth: self.vm_total_depth.clone(),
            vm_mark: self.vm_mark.clone(),
            throw_type_error_intrinsic: self.throw_type_error_intrinsic.clone(),
            array_proto_intrinsic: self.array_proto_intrinsic.clone(),
            root_array_proto: self.root_array_proto.clone(),
            vm_array_iter: self.vm_array_iter.clone(),
            array_iter_memo: fresh.array_iter_memo,
            species_memo: fresh.species_memo,
            array_iter_jit: fresh.array_iter_jit,
            array_iter_jits: alloc::vec::Vec::new(),
            promise_proto_intrinsic: self.promise_proto_intrinsic.clone(),
            symbol_proto_intrinsic: self.symbol_proto_intrinsic.clone(),
            string_proto_intrinsic: self.string_proto_intrinsic.clone(),
            bigint_proto_intrinsic: self.bigint_proto_intrinsic.clone(),
            number_proto_intrinsic: self.number_proto_intrinsic.clone(),
            boolean_proto_intrinsic: self.boolean_proto_intrinsic.clone(),
            intl_protos: self.intl_protos.clone(),
            host_persistent: self.host_persistent.clone(),
            host_persistent_free: self.host_persistent_free.clone(),
            jit_shadow_roots: self.jit_shadow_roots.clone(),
            host_native_state: fresh.host_native_state,
            legacy_regexp: self.legacy_regexp.clone(),
            limits: fresh.limits,
            interrupt: fresh.interrupt,
            agents_active: self.agents_active.clone(),
            multi_realm: self.multi_realm.clone(),
            in_created_realm: self.in_created_realm.clone(),
            running_realm: self.running_realm.clone(),
            jit_calls_off: self.jit_calls_off,
            realms_made: self.realms_made.clone(),
            epoch_owner: crate::object::new_epoch_owner(),
            epoch_intrinsics: alloc::vec::Vec::new(),
            intrinsics_stamp: self.intrinsics_stamp,
            created_fns: self.created_fns.clone(),
            created_fns_young: self.created_fns_young.clone(),
            realm_defaults: self.realm_defaults.clone(),
            jit_array_tag: self.jit_array_tag.clone(),
            jit_coll_tag: self.jit_coll_tag.clone(),
            jit_tagless: self.jit_tagless.clone(),
            coll_hint: self.coll_hint.clone(),
            str_special: self.str_special.clone(),
            regexp_special: self.regexp_special.clone(),
            str_int_memo: fresh.str_int_memo,
            str_str_memo: fresh.str_str_memo,
            vm_callee_stack: fresh.vm_callee_stack,
            vm_frames: fresh.vm_frames,
            vm_site: fresh.vm_site,
            vm_site_regs: fresh.vm_site_regs,
            vm_stack_patch: fresh.vm_stack_patch,
            private_classes: alloc::collections::BTreeMap::new(),
            vm_resumed: fresh.vm_resumed,
            vm_throw_at: fresh.vm_throw_at,
            vm_eval_pos: fresh.vm_eval_pos,
            vm_gen_running: self.vm_gen_running.clone(),
            vm_gen_native: self.vm_gen_native.clone(),
            vm_gen_native_n: self.vm_gen_native_n.clone(),
            host_roots: self.host_roots.clone(),
            vm_args_buf: fresh.vm_args_buf,
            vm_callee_args: fresh.vm_callee_args,
            vm_reg_pool: fresh.vm_reg_pool,
            gc_threshold: self.gc_threshold.clone(),
            gc_threshold_pinned: self.gc_threshold_pinned.clone(),
            gc_generational: self.gc_generational.clone(),
            gc_major_limit: self.gc_major_limit.clone(),
            gc_cycles: self.gc_cycles.clone(),
            gc_nursery: self.gc_nursery.clone(),
            ext: self.ext.clone(),
        })
    }
}
