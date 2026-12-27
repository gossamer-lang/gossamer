#[cfg(test)]
mod elision_tests {
    use gossamer_lex::{SourceMap, Span};
    use gossamer_types::TyCtxt;

    use crate::ProgramEffects;

    use super::{
        bounds_check_elim, elide_borrowed_holder_rc, elide_moved_aggregate_shares,
        elide_redundant_rc_pairs, elide_settled_guarded_walks, move_stored_rc_shares, move_vec_clone_of_dead_local,
        share_vec_clones_of_dead_payloads,
        elide_vec_clone_of_fresh_temporary,
        fuse_slice_parse_ranges, local_branch_bounds_check_elim, loop_body_has_exactly_one_vec_push,
        reserve_bound_available_at_entry, reserve_vecs_for_counted_push_loops,
        forward_moved_temporaries, scalar_replace_short_lived_aggregates,
        structural_children_are_guarded_blobs,
    };
    use crate::ir::{
        BasicBlock, BinOp, BlockId, Body, ConstValue, Local, LocalDecl, Operand, Place, Projection,
        Rvalue, Statement, StatementKind, Terminator,
    };

    fn span() -> Span {
        let mut map = SourceMap::new();
        Span::new(map.add_file("t.gos", ""), 0, 0)
    }

    /// An empty block at `span`, for struct update: a test names the fields
    /// its block is built from.
    fn block_at(span: Span) -> BasicBlock {
        BasicBlock {
            id: BlockId(0),
            stmts: Vec::new(),
            terminator: Terminator::Return,
            span,
            terminator_span: None,
            terminator_inlined: None,
        }
    }

    fn decl(ty: gossamer_types::Ty) -> LocalDecl {
        LocalDecl {
            ty,
            debug_name: None,
            mutable: false,
            region: false,
        }
    }

    fn assign(place: Place, rvalue: Rvalue) -> Statement {
        Statement {
            kind: StatementKind::Assign { place, rvalue },
            span: span(), inlined: None,
        }
    }

    fn copy(dst: u32, src: u32) -> Statement {
        assign(
            Place::local(Local(dst)),
            Rvalue::Use(Operand::Copy(Place::local(Local(src)))),
        )
    }

    fn rc_call(dst: u32, name: &'static str, arg: Place) -> Statement {
        assign(
            Place::local(Local(dst)),
            Rvalue::CallIntrinsic {
                name,
                args: vec![Operand::Copy(arg)],
            },
        )
    }

    fn is_nop(s: &Statement) -> bool {
        matches!(s.kind, StatementKind::Nop)
    }

    #[test]
    fn elides_clone_of_fresh_vec_result_payload() {
        use gossamer_types::IntTy;
        let mut tcx = TyCtxt::new();
        let unit = tcx.unit();
        let u8t = tcx.int_ty(IntTy::U8);
        let i64t = tcx.int_ty(IntTy::I64);
        let vec_u8 = tcx.intern(gossamer_types::TyKind::Vec(u8t));
        let sp = span();
        let mut body = Body {
            name: "fresh_vec_result_payload".into(),
            def: None,
            arity: 0,
            locals: vec![
                decl(unit),   // return
                decl(i64t),   // array pointer placeholder
                decl(i64t),   // result from byte array slice
                decl(vec_u8), // payload extracted from result
                decl(vec_u8), // binding copied from payload
                decl(vec_u8), // cloned binding
                decl(unit),   // retain unit
            ],
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: vec![],
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str(
                            "gos_rt_bytearr_slice_result".to_string(),
                        )),
                        args: vec![
                            Operand::Copy(Place::local(Local(1))),
                            Operand::Const(ConstValue::Int(32)),
                            Operand::Const(ConstValue::Int(0)),
                            Operand::Const(ConstValue::Int(32)),
                        ],
                        destination: Place::local(Local(2)),
                        target: Some(BlockId(1)),
                    },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: vec![
                        assign(
                            Place::local(Local(3)),
                            Rvalue::CallIntrinsic {
                                name: "gos_rt_result_payload",
                                args: vec![Operand::Copy(Place::local(Local(2)))],
                            },
                        ),
                        copy(4, 3),
                    ],
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("gos_rt_vec_clone".to_string())),
                        args: vec![Operand::Copy(Place::local(Local(4)))],
                        destination: Place::local(Local(5)),
                        target: Some(BlockId(2)),
                    },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(2),
                    stmts: vec![],
                    terminator: Terminator::Return,
                    ..block_at(sp)
                },
            ],
            span: sp,
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        };

        elide_vec_clone_of_fresh_temporary(&mut body, &tcx);

        assert!(matches!(
            body.blocks[1].terminator,
            Terminator::Goto {
                target: BlockId(2)
            }
        ));
        assert!(matches!(
            &body.blocks[1].stmts[2].kind,
            StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, args },
                ..
            } if *name == "gos_rt_vec_retain"
                && args == &[Operand::Copy(Place::local(Local(4)))]
        ));
        assert!(matches!(
            &body.blocks[1].stmts[3].kind,
            StatementKind::Assign {
                place,
                rvalue: Rvalue::Use(Operand::Copy(source)),
            } if *place == Place::local(Local(5)) && *source == Place::local(Local(4))
        ));
    }

    #[test]
    fn scalar_replaces_non_escaping_field_only_aggregate() {
        use gossamer_types::IntTy;
        let mut tcx = TyCtxt::new();
        let i64t = tcx.int_ty(IntTy::I64);
        let pair = tcx.intern(gossamer_types::TyKind::Tuple(vec![i64t, i64t]));
        let mut body = Body {
            name: "scalar_replace".into(),
            def: None,
            arity: 0,
            locals: vec![decl(i64t), decl(i64t), decl(i64t), decl(pair), decl(i64t)],
            blocks: vec![BasicBlock {
                id: BlockId(0),
                stmts: vec![
                    assign(
                        Place::local(Local(1)),
                        Rvalue::Use(Operand::Const(ConstValue::Int(10))),
                    ),
                    assign(
                        Place::local(Local(2)),
                        Rvalue::Use(Operand::Const(ConstValue::Int(20))),
                    ),
                    assign(
                        Place::local(Local(3)),
                        Rvalue::Aggregate {
                            kind: crate::AggregateKind::Tuple,
                            operands: vec![
                                Operand::Copy(Place::local(Local(1))),
                                Operand::Copy(Place::local(Local(2))),
                            ],
                        },
                    ),
                    assign(
                        Place::local(Local(4)),
                        Rvalue::Use(Operand::Copy(Place {
                            local: Local(3),
                            projection: vec![Projection::Field(1)],
                        })),
                    ),
                    copy(0, 4),
                ],
                terminator: Terminator::Return,
                ..block_at(span())
            }],
            span: span(),
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        };

        scalar_replace_short_lived_aggregates(&mut body);

        assert!(is_nop(&body.blocks[0].stmts[2]));
        assert!(matches!(
            &body.blocks[0].stmts[3].kind,
            StatementKind::Assign {
                rvalue: Rvalue::Use(Operand::Copy(place)),
                ..
            } if *place == Place::local(Local(2))
        ));
    }

    /// `fn pick(flag: bool) -> (i64, i64, i64)` whose arms each build a value
    /// in a temporary `_2` and join at `_0 = _2`. With `chained`, the first
    /// arm runs on into the second arm's block instead of the join, and the
    /// join moves `_2` into the local `_3` the answer is then read from.
    fn arms_joining_at_a_move(chained: bool) -> (Body, TyCtxt) {
        use gossamer_types::IntTy;
        let mut tcx = TyCtxt::new();
        let i64t = tcx.int_ty(IntTy::I64);
        let boolt = tcx.bool_ty();
        let triple = tcx.intern(gossamer_types::TyKind::Tuple(vec![i64t, i64t, i64t]));
        let build = |base: i128| {
            assign(
                Place::local(Local(2)),
                Rvalue::Aggregate {
                    kind: crate::AggregateKind::Tuple,
                    operands: (base..base + 3)
                        .map(|n| Operand::Const(ConstValue::Int(n)))
                        .collect(),
                },
            )
        };
        let arm = |id: u32, base: i128, next: u32| BasicBlock {
            id: BlockId(id),
            stmts: vec![build(base)],
            terminator: Terminator::Goto {
                target: BlockId(next),
            },
            ..block_at(span())
        };
        let body = Body {
            name: "pick".into(),
            def: None,
            arity: 1,
            locals: vec![decl(triple), decl(boolt), decl(triple), decl(triple)],
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: Vec::new(),
                    terminator: Terminator::SwitchInt {
                        discriminant: Operand::Copy(Place::local(Local(1))),
                        arms: vec![(0, BlockId(2))],
                        default: BlockId(1),
                    },
                    ..block_at(span())
                },
                arm(1, 1, if chained { 2 } else { 3 }),
                arm(2, 4, 3),
                BasicBlock {
                    id: BlockId(3),
                    stmts: if chained {
                        let first = Place {
                            local: Local(3),
                            projection: vec![Projection::Field(0)],
                        };
                        vec![
                            copy(3, 2),
                            assign(
                                Place::local(Local(0)),
                                Rvalue::Aggregate {
                                    kind: crate::AggregateKind::Tuple,
                                    operands: vec![
                                        Operand::Copy(first),
                                        Operand::Const(ConstValue::Int(0)),
                                        Operand::Const(ConstValue::Int(0)),
                                    ],
                                },
                            ),
                        ]
                    } else {
                        vec![copy(0, 2)]
                    },
                    terminator: Terminator::Return,
                    ..block_at(span())
                },
            ],
            span: span(),
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        };
        (body, tcx)
    }

    fn assigns_whole(stmt: &Statement, local: u32) -> bool {
        matches!(&stmt.kind, StatementKind::Assign { place, .. }
            if *place == Place::local(Local(local)))
    }

    #[test]
    fn arms_that_each_build_the_answer_build_it_in_place() {
        let (mut body, tcx) = arms_joining_at_a_move(false);

        forward_moved_temporaries(&mut body, &tcx);

        assert!(assigns_whole(&body.blocks[1].stmts[0], 0), "{:?}", body.blocks[1]);
        assert!(assigns_whole(&body.blocks[2].stmts[0], 0), "{:?}", body.blocks[2]);
        assert!(is_nop(&body.blocks[3].stmts[0]), "{:?}", body.blocks[3]);
    }

    #[test]
    fn an_arm_that_runs_into_another_definition_keeps_its_temporary() {
        let (mut body, tcx) = arms_joining_at_a_move(true);

        forward_moved_temporaries(&mut body, &tcx);

        assert!(assigns_whole(&body.blocks[1].stmts[0], 2), "{:?}", body.blocks[1]);
        assert!(assigns_whole(&body.blocks[2].stmts[0], 2), "{:?}", body.blocks[2]);
        assert!(!is_nop(&body.blocks[3].stmts[0]), "{:?}", body.blocks[3]);
    }

    /// `fn poll(more: bool) -> (i64, i64, i64)`: a loop that calls `take`
    /// into `_2` each turn, answers `_2` when its tag is set, and answers a
    /// value of its own once the loop ends.
    fn loop_answering_its_last_take() -> (Body, TyCtxt) {
        use gossamer_types::IntTy;
        let mut tcx = TyCtxt::new();
        let i64t = tcx.int_ty(IntTy::I64);
        let boolt = tcx.bool_ty();
        let triple = tcx.intern(gossamer_types::TyKind::Tuple(vec![i64t, i64t, i64t]));
        let field0 = Place {
            local: Local(2),
            projection: vec![Projection::Field(0)],
        };
        let goto = |id: u32, stmts: Vec<Statement>, target: u32| BasicBlock {
            id: BlockId(id),
            stmts,
            terminator: Terminator::Goto {
                target: BlockId(target),
            },
            ..block_at(span())
        };
        let body = Body {
            name: "poll".into(),
            def: None,
            arity: 1,
            locals: vec![decl(triple), decl(boolt), decl(triple), decl(boolt)],
            blocks: vec![
                goto(0, Vec::new(), 1),
                BasicBlock {
                    id: BlockId(1),
                    stmts: Vec::new(),
                    terminator: Terminator::SwitchInt {
                        discriminant: Operand::Copy(Place::local(Local(1))),
                        arms: vec![(0, BlockId(3))],
                        default: BlockId(2),
                    },
                    ..block_at(span())
                },
                BasicBlock {
                    id: BlockId(2),
                    stmts: Vec::new(),
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("take".into())),
                        args: Vec::new(),
                        destination: Place::local(Local(2)),
                        target: Some(BlockId(4)),
                    },
                    ..block_at(span())
                },
                BasicBlock {
                    id: BlockId(3),
                    stmts: vec![assign(
                        Place::local(Local(0)),
                        Rvalue::Aggregate {
                            kind: crate::AggregateKind::Tuple,
                            operands: vec![Operand::Const(ConstValue::Int(1)); 3],
                        },
                    )],
                    terminator: Terminator::Return,
                    ..block_at(span())
                },
                BasicBlock {
                    id: BlockId(4),
                    stmts: vec![assign(
                        Place::local(Local(3)),
                        Rvalue::BinaryOp {
                            op: BinOp::Eq,
                            lhs: Operand::Copy(field0),
                            rhs: Operand::Const(ConstValue::Int(0)),
                        },
                    )],
                    terminator: Terminator::SwitchInt {
                        discriminant: Operand::Copy(Place::local(Local(3))),
                        arms: vec![(0, BlockId(5))],
                        default: BlockId(1),
                    },
                    ..block_at(span())
                },
                BasicBlock {
                    id: BlockId(5),
                    stmts: vec![copy(0, 2)],
                    terminator: Terminator::Return,
                    ..block_at(span())
                },
            ],
            span: span(),
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        };
        (body, tcx)
    }

    /// `fn step(carrier: i64) -> i64`: `callee(carrier)` defines the triple
    /// `_3`, which moves whole into `_2`, optionally after releasing part of
    /// `_2`'s old value, and `_2.1` is answered.
    fn call_moved_into_a_local(callee: &str, release_old: bool) -> (Body, TyCtxt) {
        use gossamer_types::IntTy;
        let mut tcx = TyCtxt::new();
        let i64t = tcx.int_ty(IntTy::I64);
        let unit = tcx.unit();
        let triple = tcx.intern(gossamer_types::TyKind::Tuple(vec![i64t, i64t, i64t]));
        let field = |local: u32, index: u32| Place {
            local: Local(local),
            projection: vec![Projection::Field(index)],
        };
        let mut moved = Vec::new();
        if release_old {
            moved.push(rc_call(4, "gos_rt_rc_release", field(2, 0)));
        }
        moved.push(copy(2, 3));
        moved.push(assign(Place::local(Local(0)), Rvalue::Use(Operand::Copy(field(2, 1)))));
        let body = Body {
            name: "step".into(),
            def: None,
            arity: 1,
            locals: vec![decl(i64t), decl(i64t), decl(triple), decl(triple), decl(unit)],
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: Vec::new(),
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str(callee.into())),
                        args: vec![Operand::Copy(Place::local(Local(1)))],
                        destination: Place::local(Local(3)),
                        target: Some(BlockId(1)),
                    },
                    ..block_at(span())
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: moved,
                    terminator: Terminator::Return,
                    ..block_at(span())
                },
            ],
            span: span(),
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        };
        (body, tcx)
    }

    fn call_destination(body: &Body) -> Local {
        match &body.blocks[0].terminator {
            Terminator::Call { destination, .. } => destination.local,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_unwrap_answered_from_the_frame_keeps_its_temporary() {
        use gossamer_types::IntTy;
        let mut tcx = TyCtxt::new();
        let i64t = tcx.int_ty(IntTy::I64);
        let triple = tcx.intern(gossamer_types::TyKind::Tuple(vec![i64t, i64t, i64t]));
        let mut body = Body {
            name: "take".into(),
            def: None,
            arity: 1,
            locals: vec![decl(triple), decl(i64t), decl(triple)],
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: Vec::new(),
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("gos_rt_option_unwrap".into())),
                        args: vec![Operand::Copy(Place::local(Local(1)))],
                        destination: Place::local(Local(2)),
                        target: Some(BlockId(1)),
                    },
                    ..block_at(span())
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: vec![copy(0, 2)],
                    terminator: Terminator::Return,
                    ..block_at(span())
                },
            ],
            span: span(),
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        };

        forward_moved_temporaries(&mut body, &tcx);

        assert_eq!(call_destination(&body), Local(2), "{:?}", body.blocks);
    }

    #[test]
    fn an_unwrapped_aggregate_is_built_in_the_local_it_moves_to() {
        for name in ["gos_rt_option_unwrap", "gos_rt_result_unwrap"] {
            let (mut body, tcx) = call_moved_into_a_local(name, false);

            forward_moved_temporaries(&mut body, &tcx);

            assert_eq!(call_destination(&body), Local(2), "{name}");
            assert!(is_nop(&body.blocks[1].stmts[0]), "{name}: {:?}", body.blocks[1]);
        }
    }

    #[test]
    fn a_runtime_answer_that_may_be_held_storage_keeps_its_temporary() {
        let (mut body, tcx) = call_moved_into_a_local("gos_rt_vec_get_ptr", false);

        forward_moved_temporaries(&mut body, &tcx);

        assert_eq!(call_destination(&body), Local(3));
        assert!(assigns_whole(&body.blocks[1].stmts[0], 2), "{:?}", body.blocks[1]);
    }

    #[test]
    fn an_unwrap_copies_its_payload_before_the_old_value_is_released() {
        let (mut body, tcx) = call_moved_into_a_local("gos_rt_option_unwrap", true);

        forward_moved_temporaries(&mut body, &tcx);

        assert_eq!(call_destination(&body), Local(3));
        assert!(assigns_whole(&body.blocks[1].stmts[1], 2), "{:?}", body.blocks[1]);
    }

    #[test]
    fn a_program_call_still_builds_in_place_after_the_old_value_is_released() {
        let (mut body, tcx) = call_moved_into_a_local("take", true);

        forward_moved_temporaries(&mut body, &tcx);

        assert_eq!(call_destination(&body), Local(2));
    }

    #[test]
    fn a_value_redefined_each_turn_and_answered_on_one_exit_lives_in_the_return_slot() {
        let (mut body, tcx) = loop_answering_its_last_take();

        forward_moved_temporaries(&mut body, &tcx);

        assert!(
            matches!(&body.blocks[2].terminator, Terminator::Call { destination, .. }
                if *destination == Place::local(Local(0))),
            "{:?}",
            body.blocks[2].terminator
        );
        assert!(is_nop(&body.blocks[5].stmts[0]), "{:?}", body.blocks[5]);
        assert!(
            assigns_whole(&body.blocks[3].stmts[0], 0),
            "the other exit still answers its own value: {:?}",
            body.blocks[3]
        );
    }

    #[test]
    fn scalar_replacement_keeps_an_aggregate_built_in_the_return_slot() {
        use gossamer_types::IntTy;
        let mut tcx = TyCtxt::new();
        let i64t = tcx.int_ty(IntTy::I64);
        let pair = tcx.intern(gossamer_types::TyKind::Tuple(vec![i64t, i64t]));
        let mut body = Body {
            name: "scalar_replace_return".into(),
            def: None,
            arity: 1,
            locals: vec![decl(pair), decl(i64t)],
            blocks: vec![BasicBlock {
                id: BlockId(0),
                stmts: vec![assign(
                    Place::local(Local(0)),
                    Rvalue::Aggregate {
                        kind: crate::AggregateKind::Tuple,
                        operands: vec![
                            Operand::Copy(Place::local(Local(1))),
                            Operand::Const(ConstValue::Int(7)),
                        ],
                    },
                )],
                terminator: Terminator::Return,
                ..block_at(span())
            }],
            span: span(),
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        };

        scalar_replace_short_lived_aggregates(&mut body);

        assert!(!is_nop(&body.blocks[0].stmts[0]));
    }

    #[test]
    fn scalar_replacement_preserves_construction_time_snapshot() {
        use gossamer_types::IntTy;
        let mut tcx = TyCtxt::new();
        let i64t = tcx.int_ty(IntTy::I64);
        let pair = tcx.intern(gossamer_types::TyKind::Tuple(vec![i64t, i64t]));
        let mut body = Body {
            name: "scalar_replace_snapshot".into(),
            def: None,
            arity: 0,
            locals: vec![decl(i64t), decl(i64t), decl(i64t), decl(pair), decl(i64t)],
            blocks: vec![BasicBlock {
                id: BlockId(0),
                stmts: vec![
                    assign(
                        Place::local(Local(1)),
                        Rvalue::Use(Operand::Const(ConstValue::Int(10))),
                    ),
                    assign(
                        Place::local(Local(2)),
                        Rvalue::Use(Operand::Const(ConstValue::Int(20))),
                    ),
                    assign(
                        Place::local(Local(3)),
                        Rvalue::Aggregate {
                            kind: crate::AggregateKind::Tuple,
                            operands: vec![
                                Operand::Copy(Place::local(Local(1))),
                                Operand::Copy(Place::local(Local(2))),
                            ],
                        },
                    ),
                    assign(
                        Place::local(Local(1)),
                        Rvalue::Use(Operand::Const(ConstValue::Int(99))),
                    ),
                    assign(
                        Place::local(Local(4)),
                        Rvalue::Use(Operand::Copy(Place {
                            local: Local(3),
                            projection: vec![Projection::Field(0)],
                        })),
                    ),
                ],
                terminator: Terminator::Return,
                ..block_at(span())
            }],
            span: span(),
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        };

        scalar_replace_short_lived_aggregates(&mut body);

        assert!(
            !is_nop(&body.blocks[0].stmts[2]),
            "rewriting through a later source mutation would lose the snapshot"
        );
    }

    #[test]
    fn scalar_replacement_keeps_aggregate_used_by_successor_block() {
        use gossamer_types::IntTy;
        let mut tcx = TyCtxt::new();
        let i64t = tcx.int_ty(IntTy::I64);
        let pair = tcx.intern(gossamer_types::TyKind::Tuple(vec![i64t, i64t]));
        let mut body = Body {
            name: "scalar_replace_successor_use".into(),
            def: None,
            arity: 0,
            locals: vec![decl(i64t), decl(i64t), decl(i64t), decl(pair), decl(i64t)],
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: vec![
                        assign(
                            Place::local(Local(1)),
                            Rvalue::Use(Operand::Const(ConstValue::Int(10))),
                        ),
                        assign(
                            Place::local(Local(2)),
                            Rvalue::Use(Operand::Const(ConstValue::Int(20))),
                        ),
                        assign(
                            Place::local(Local(3)),
                            Rvalue::Aggregate {
                                kind: crate::AggregateKind::Tuple,
                                operands: vec![
                                    Operand::Copy(Place::local(Local(1))),
                                    Operand::Copy(Place::local(Local(2))),
                                ],
                            },
                        ),
                    ],
                    terminator: Terminator::Goto {
                        target: BlockId(1),
                    },
                    ..block_at(span())
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: vec![assign(
                        Place::local(Local(4)),
                        Rvalue::Use(Operand::Copy(Place {
                            local: Local(3),
                            projection: vec![Projection::Field(1)],
                        })),
                    )],
                    terminator: Terminator::Return,
                    ..block_at(span())
                },
            ],
            span: span(),
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        };

        scalar_replace_short_lived_aggregates(&mut body);

        assert!(
            !is_nop(&body.blocks[0].stmts[2]),
            "an aggregate read in a successor block must remain materialized"
        );
    }

    fn intrinsic_name(s: &Statement) -> Option<&str> {
        match &s.kind {
            StatementKind::Assign {
                rvalue: Rvalue::CallIntrinsic { name, .. },
                ..
            } => Some(name),
            _ => None,
        }
    }

    /// A single block: `holder = Copy(x); <mid>; retain(x); <between>;
    /// release(x); <tail>` and a `Return`. `x` is `Local(1)` (a String),
    /// `holder` is `Local(2)`.
    fn body_with(
        tcx: &mut TyCtxt,
        mid: Vec<Statement>,
        between: Vec<Statement>,
        tail: Vec<Statement>,
    ) -> Body {
        let unit = tcx.unit();
        let s = tcx.string_ty();
        let locals = vec![
            decl(unit), // L0 return
            decl(s),    // L1 x
            decl(s),    // L2 holder
            decl(s),    // L3 spare String
            decl(unit), // L4 retain dest
            decl(unit), // L5 release dest
        ];
        let mut stmts = vec![copy(2, 1)];
        stmts.extend(mid);
        stmts.push(rc_call(4, "gos_rt_rc_retain", Place::local(Local(1))));
        stmts.extend(between);
        stmts.push(rc_call(5, "gos_rt_rc_release", Place::local(Local(1))));
        stmts.extend(tail);
        Body {
            name: "t".into(),
            def: None,
            arity: 0,
            locals,
            blocks: vec![BasicBlock {
                id: BlockId(0),
                stmts,
                terminator: Terminator::Return,
                ..block_at(span())
            }],
            span: span(),
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        }
    }

    /// `L2 = Copy(L1.0); retain(L2); <mid>; L3 = gos_rt_vec_len(L2)` then
    /// `release(L2); Return` in a second block. `L1` is a by-value
    /// `(Vec<i64>, i64)` parameter and `L2` the holder its Vec is read through.
    fn holder_body(tcx: &mut TyCtxt, mid: Vec<Statement>) -> Body {
        let unit = tcx.unit();
        let i64_ty = tcx.int_ty(gossamer_types::IntTy::I64);
        let vec_ty = tcx.intern(gossamer_types::TyKind::Vec(i64_ty));
        let pair = tcx.intern(gossamer_types::TyKind::Tuple(vec![vec_ty, i64_ty]));
        let locals = vec![
            decl(unit),   // L0 return
            decl(pair),   // L1 parameter
            decl(vec_ty), // L2 holder
            decl(i64_ty), // L3 len
            decl(unit),   // L4 retain dest
            decl(unit),   // L5 release dest
            decl(vec_ty), // L6 another Vec
        ];
        let mut stmts = vec![assign(
            Place::local(Local(2)),
            Rvalue::Use(Operand::Copy(Place {
                local: Local(1),
                projection: vec![Projection::Field(0)],
            })),
        )];
        stmts.push(rc_call(4, "gos_rt_vec_retain", Place::local(Local(2))));
        stmts.extend(mid);
        Body {
            name: "t".into(),
            def: None,
            arity: 1,
            locals,
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts,
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("gos_rt_vec_len".into())),
                        args: vec![Operand::Copy(Place::local(Local(2)))],
                        destination: Place::local(Local(3)),
                        target: Some(BlockId(1)),
                    },
                    ..block_at(span())
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: vec![rc_call(5, "gos_rt_vec_free", Place::local(Local(2)))],
                    terminator: Terminator::Return,
                    ..block_at(span())
                },
            ],
            span: span(),
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        }
    }

    #[test]
    fn elides_share_of_holder_that_borrows_a_field() {
        let mut tcx = TyCtxt::new();
        let mut body = holder_body(&mut tcx, vec![]);
        elide_borrowed_holder_rc(&mut body, &tcx, &crate::opt::CalleeParams::unknown());
        assert!(is_nop(&body.blocks[0].stmts[1]), "retain of the holder should go");
        assert!(is_nop(&body.blocks[1].stmts[0]), "release of the holder should go");
        assert!(
            matches!(body.blocks[0].stmts[0].kind, StatementKind::Assign { .. }),
            "the borrowing copy itself stays"
        );
    }

    /// `L2 = gos_rt_vec_get_ptr(L1, 0); L3 = Copy(L2.1); retain(L3);
    /// L4 = gos_rt_vec_len(L3)` then `release(L3); Return`, where `L1` is a
    /// `Vec<(i64, Vec<i64>)>` parameter: the shape of
    /// `for x in self.rows[i].items`.
    #[test]
    fn elides_share_of_holder_read_through_an_element_address() {
        let mut tcx = TyCtxt::new();
        let unit = tcx.unit();
        let i64_ty = tcx.int_ty(gossamer_types::IntTy::I64);
        let vec_ty = tcx.intern(gossamer_types::TyKind::Vec(i64_ty));
        let row = tcx.intern(gossamer_types::TyKind::Tuple(vec![i64_ty, vec_ty]));
        let rows = tcx.intern(gossamer_types::TyKind::Vec(row));
        let locals = vec![
            decl(unit),   // L0 return
            decl(rows),   // L1 parameter
            decl(i64_ty), // L2 element address
            decl(vec_ty), // L3 holder
            decl(i64_ty), // L4 len
            decl(unit),   // L5 retain dest
            decl(unit),   // L6 release dest
        ];
        let mut body = Body {
            name: "t".into(),
            def: None,
            arity: 1,
            locals,
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: vec![],
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("gos_rt_vec_get_ptr".into())),
                        args: vec![
                            Operand::Copy(Place::local(Local(1))),
                            Operand::Const(ConstValue::Int(0)),
                        ],
                        destination: Place::local(Local(2)),
                        target: Some(BlockId(1)),
                    },
                    ..block_at(span())
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: vec![
                        assign(
                            Place::local(Local(3)),
                            Rvalue::Use(Operand::Copy(Place {
                                local: Local(2),
                                projection: vec![Projection::Field(1)],
                            })),
                        ),
                        rc_call(5, "gos_rt_vec_retain", Place::local(Local(3))),
                    ],
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("gos_rt_vec_len".into())),
                        args: vec![Operand::Copy(Place::local(Local(3)))],
                        destination: Place::local(Local(4)),
                        target: Some(BlockId(2)),
                    },
                    ..block_at(span())
                },
                BasicBlock {
                    id: BlockId(2),
                    stmts: vec![rc_call(6, "gos_rt_vec_free", Place::local(Local(3)))],
                    terminator: Terminator::Return,
                    ..block_at(span())
                },
            ],
            span: span(),
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        };
        elide_borrowed_holder_rc(&mut body, &tcx, &crate::opt::CalleeParams::unknown());
        assert!(is_nop(&body.blocks[1].stmts[1]), "retain of the holder should go");
        assert!(is_nop(&body.blocks[2].stmts[0]), "release of the holder should go");
    }

    #[test]
    fn keeps_share_of_holder_when_its_source_is_written_before_the_read() {
        let mut tcx = TyCtxt::new();
        // `L1.0 = Copy(L6)` replaces the Vec the holder borrows before the
        // holder is read, so the holder's own share is what keeps it alive.
        let overwrite = assign(
            Place {
                local: Local(1),
                projection: vec![Projection::Field(0)],
            },
            Rvalue::Use(Operand::Copy(Place::local(Local(6)))),
        );
        let mut body = holder_body(&mut tcx, vec![overwrite]);
        elide_borrowed_holder_rc(&mut body, &tcx, &crate::opt::CalleeParams::unknown());
        assert_eq!(intrinsic_name(&body.blocks[0].stmts[1]), Some("gos_rt_vec_retain"));
        assert_eq!(intrinsic_name(&body.blocks[1].stmts[0]), Some("gos_rt_vec_free"));
    }

    /// `L2 = Copy(L1.0); vec_retain(L2.0); f(L2)` then `vec_free(L2.0); Return`.
    /// `L1` is a `&mut Outer` parameter and `L2` a copy of its `Inner` field,
    /// whose `Vec` field is what carries the copy's share.
    fn field_holder_body(tcx: &mut TyCtxt, mid: Vec<Statement>) -> Body {
        let unit = tcx.unit();
        let i64_ty = tcx.int_ty(gossamer_types::IntTy::I64);
        let vec_ty = tcx.intern(gossamer_types::TyKind::Vec(i64_ty));
        let inner = tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(1),
            substs: gossamer_types::Substs::new(),
        });
        tcx.register_struct_fields(gossamer_resolve::DefId::local(1), vec![vec_ty, i64_ty]);
        let outer = tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(2),
            substs: gossamer_types::Substs::new(),
        });
        tcx.register_struct_fields(gossamer_resolve::DefId::local(2), vec![inner, i64_ty]);
        let outer_ref = tcx.intern(gossamer_types::TyKind::Ref {
            mutability: gossamer_types::Mutbl::Mut,
            inner: outer,
        });
        let field = |local: u32| Place {
            local: Local(local),
            projection: vec![Projection::Field(0)],
        };
        let locals = vec![
            decl(unit),      // L0 return
            decl(outer_ref), // L1 &mut Outer
            decl(inner),     // L2 holder
            decl(i64_ty),    // L3 call result
            decl(unit),      // L4 retain dest
            decl(unit),      // L5 release dest
            decl(inner),     // L6 spare Inner
        ];
        let mut stmts = vec![assign(
            Place::local(Local(2)),
            Rvalue::Use(Operand::Copy(field(1))),
        )];
        stmts.push(rc_call(4, "gos_rt_vec_retain", field(2)));
        stmts.extend(mid);
        Body {
            name: "t".into(),
            def: None,
            arity: 1,
            locals,
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts,
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("Inner::get".into())),
                        args: vec![Operand::Copy(Place::local(Local(2)))],
                        destination: Place::local(Local(3)),
                        target: Some(BlockId(1)),
                    },
                    ..block_at(span())
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: vec![rc_call(5, "gos_rt_vec_free", field(2))],
                    terminator: Terminator::Return,
                    ..block_at(span())
                },
            ],
            span: span(),
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        }
    }

    /// A statement calling `name(Copy(local), Const(meta))`, the shape a
    /// guarded aggregate's copy-blob walk takes.
    fn walk_call(dst: u32, name: &'static str, local: u32, meta: &str) -> Statement {
        assign(
            Place::local(Local(dst)),
            Rvalue::CallIntrinsic {
                name,
                args: vec![
                    Operand::Copy(Place::local(Local(local))),
                    Operand::Const(ConstValue::Str(meta.to_string())),
                ],
            },
        )
    }

    /// `L2 = Copy(L1.0); aggr_retain_children(L2, meta); f(L2)` then
    /// `aggr_release_children(L2, meta); Return`. `L1` is a tuple parameter
    /// holding the guarded struct the holder copies.
    fn guarded_holder_body(tcx: &mut TyCtxt, meta: &str) -> Body {
        let unit = tcx.unit();
        let i64_ty = tcx.int_ty(gossamer_types::IntTy::I64);
        let node = tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(7),
            substs: gossamer_types::Substs::new(),
        });
        tcx.register_aggr_copy_meta(node, "gos_rc_meta_copyblob_1");
        let pair = tcx.intern(gossamer_types::TyKind::Tuple(vec![node, i64_ty]));
        let locals = vec![
            decl(unit),   // L0 return
            decl(pair),   // L1 parameter
            decl(node),   // L2 holder
            decl(i64_ty), // L3 call result
            decl(unit),   // L4 retain dest
            decl(unit),   // L5 release dest
        ];
        let stmts = vec![
            assign(
                Place::local(Local(2)),
                Rvalue::Use(Operand::Copy(Place {
                    local: Local(1),
                    projection: vec![Projection::Field(0)],
                })),
            ),
            walk_call(4, "gos_rt_aggr_retain_children", 2, "gos_rc_meta_copyblob_1"),
        ];
        Body {
            name: "t".into(),
            def: None,
            arity: 1,
            locals,
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts,
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("Node::sym".into())),
                        args: vec![Operand::Copy(Place::local(Local(2)))],
                        destination: Place::local(Local(3)),
                        target: Some(BlockId(1)),
                    },
                    ..block_at(span())
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: vec![walk_call(5, "gos_rt_aggr_release_children", 2, meta)],
                    terminator: Terminator::Return,
                    ..block_at(span())
                },
            ],
            span: span(),
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        }
    }

    /// `zero(L2); release(L2); L2 = <mint>; retain(L2); L3 = L2; retain(L3);
    /// release(L2); zero(L2)` then a return sweep releasing both.
    fn moved_aggregate_body(tcx: &mut TyCtxt) -> Body {
        let unit = tcx.unit();
        let i64_ty = tcx.int_ty(gossamer_types::IntTy::I64);
        let node = tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(31),
            substs: gossamer_types::Substs::new(),
        });
        tcx.register_aggr_copy_meta(node, "gos_rc_meta_copyblob_5");
        let meta = "gos_rc_meta_copyblob_5";
        let locals = vec![
            decl(unit),   // L0 return
            decl(i64_ty), // L1 parameter
            decl(node),   // L2 the minted value
            decl(node),   // L3 where it moves
            decl(unit),
            decl(unit),
            decl(unit),
            decl(unit),
            decl(unit),
            decl(unit),
            decl(unit),
        ];
        Body {
            name: "t".into(),
            def: None,
            arity: 1,
            locals,
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: vec![
                        walk_call(4, "gos_rt_aggr_zero_guarded", 2, meta),
                        walk_call(5, "gos_rt_aggr_release_children", 2, meta),
                        assign(
                            Place::local(Local(2)),
                            Rvalue::Aggregate {
                                kind: crate::ir::AggregateKind::Tuple,
                                operands: vec![Operand::Copy(Place::local(Local(1)))],
                            },
                        ),
                        walk_call(6, "gos_rt_aggr_retain_children", 2, meta),
                        copy(3, 2),
                        walk_call(7, "gos_rt_aggr_retain_children", 3, meta),
                        walk_call(8, "gos_rt_aggr_release_children", 2, meta),
                        walk_call(9, "gos_rt_aggr_zero_guarded", 2, meta),
                        walk_call(10, "gos_rt_aggr_release_children", 2, meta),
                    ],
                    terminator: Terminator::Return,
                    ..block_at(span())
                },
            ],
            span: span(),
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        }
    }

    #[test]
    fn a_structural_box_takes_a_moved_share_only_when_it_names_the_guarded_blobs() {
        use gossamer_abi::rc::{
            RC_CHILD_BLOB_ANY, RC_CHILD_BLOB_OK, RC_CHILD_KIND_SHIFT, RC_CHILD_RC,
            RC_KIND_STRUCT, RC_KIND_STRUCT_GUARDED,
        };
        let blob = |kind: i64, word: i64| (kind << RC_CHILD_KIND_SHIFT) | word;
        // `struct Tree { item: i64, left: Option<Tree>, right: Option<Tree> }`
        let tree_box = [RC_KIND_STRUCT, 1, 0, 2, blob(RC_CHILD_BLOB_OK, 2), blob(RC_CHILD_BLOB_OK, 4)];
        let tree_walk = [RC_KIND_STRUCT_GUARDED, 2, 0, 1, 2, 0, 3, 4];
        assert!(structural_children_are_guarded_blobs(&tree_box, &tree_walk));
        // A `String` field is a child the box owns that the guarded walk never releases.
        let named_box = [RC_KIND_STRUCT, 1, 0, 2, blob(RC_CHILD_RC, 0), blob(RC_CHILD_BLOB_OK, 2)];
        let named_walk = [RC_KIND_STRUCT_GUARDED, 1, 0, 1, 2];
        assert!(!structural_children_are_guarded_blobs(&named_box, &named_walk));
        // The same payload word under a different arm gate is a different child.
        let any_box = [RC_KIND_STRUCT, 1, 0, 1, blob(RC_CHILD_BLOB_ANY, 2)];
        let ok_walk = [RC_KIND_STRUCT_GUARDED, 1, 0, 1, 2];
        assert!(!structural_children_are_guarded_blobs(&any_box, &ok_walk));
    }

    #[test]
    fn cancels_the_pair_a_whole_aggregate_move_leaves_behind() {
        let mut tcx = TyCtxt::new();
        let mut body = moved_aggregate_body(&mut tcx);
        elide_moved_aggregate_shares(&mut body, &tcx);
        let names: Vec<Option<&str>> = body.blocks[0].stmts.iter().map(intrinsic_name).collect();
        assert!(
            is_nop(&body.blocks[0].stmts[5]),
            "the destination's retain moves the source's share, so it goes: {names:?}"
        );
        assert!(
            is_nop(&body.blocks[0].stmts[6]),
            "the source's release goes with it: {names:?}"
        );
        assert_eq!(
            intrinsic_name(&body.blocks[0].stmts[3]),
            Some("gos_rt_aggr_retain_children"),
            "the mint's own share stays"
        );
        assert_eq!(
            intrinsic_name(&body.blocks[0].stmts[7]),
            Some("gos_rt_aggr_zero_guarded"),
            "the zero stays so every later walk is a no-op"
        );
    }

    #[test]
    fn drops_the_walk_that_stands_on_zeroed_words_and_the_zero_nothing_reads() {
        let mut tcx = TyCtxt::new();
        let mut body = moved_aggregate_body(&mut tcx);
        elide_settled_guarded_walks(&mut body);
        assert!(
            is_nop(&body.blocks[0].stmts[1]),
            "the release right after the entry zero walks nothing"
        );
        assert!(
            is_nop(&body.blocks[0].stmts[0]),
            "the entry zero has no reader left"
        );
        assert!(
            is_nop(&body.blocks[0].stmts[8]),
            "the sweep release stands on the words the second zero cleared"
        );
        assert_eq!(
            intrinsic_name(&body.blocks[0].stmts[6]),
            Some("gos_rt_aggr_release_children"),
            "the release of live words stays"
        );
    }

    /// `L2 = 0` at entry, a branch, then on one arm `release(L2); L2 = <call>;
    /// retain(L2); release(L2)` and on the other `L2 = <param>; release(L2)`.
    fn option_holder_body(tcx: &mut TyCtxt) -> Body {
        let unit = tcx.unit();
        let i64_ty = tcx.int_ty(gossamer_types::IntTy::I64);
        let node = tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(41),
            substs: gossamer_types::Substs::new(),
        });
        tcx.register_aggr_copy_meta(node, "gos_rc_meta_copyblob_9");
        let locals = vec![
            decl(unit),   // L0 return
            decl(i64_ty), // L1 parameter
            decl(i64_ty), // L2 option holder
            decl(i64_ty), // L3 branch condition
            decl(unit),
            decl(unit),
            decl(unit),
            decl(unit),
        ];
        let zero = |local: u32| {
            assign(
                Place::local(Local(local)),
                Rvalue::Use(Operand::Const(ConstValue::Int(0))),
            )
        };
        Body {
            name: "t".into(),
            def: None,
            arity: 1,
            locals,
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: vec![zero(2)],
                    terminator: Terminator::SwitchInt {
                        discriminant: Operand::Copy(Place::local(Local(3))),
                        arms: vec![(0, BlockId(2))],
                        default: BlockId(1),
                    },
                    ..block_at(span())
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: vec![rc_call(4, "gos_rt_option_slot_release", Place::local(Local(2)))],
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("mint".into())),
                        args: vec![],
                        destination: Place::local(Local(2)),
                        target: Some(BlockId(3)),
                    },
                    ..block_at(span())
                },
                BasicBlock {
                    id: BlockId(2),
                    stmts: vec![
                        copy(2, 1),
                        rc_call(5, "gos_rt_option_slot_release", Place::local(Local(2))),
                    ],
                    terminator: Terminator::Return,
                    ..block_at(span())
                },
                BasicBlock {
                    id: BlockId(3),
                    stmts: vec![
                        rc_call(6, "gos_rt_option_slot_retain", Place::local(Local(2))),
                        rc_call(7, "gos_rt_option_slot_release", Place::local(Local(2))),
                    ],
                    terminator: Terminator::Return,
                    ..block_at(span())
                },
            ],
            span: span(),
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        }
    }

    #[test]
    fn drops_the_option_slot_release_that_reads_the_entry_zero() {
        let mut tcx = TyCtxt::new();
        let mut body = option_holder_body(&mut tcx);
        elide_settled_guarded_walks(&mut body);
        assert!(
            is_nop(&body.blocks[1].stmts[0]),
            "the release before the first assignment reads the entry zero"
        );
        assert_eq!(
            intrinsic_name(&body.blocks[2].stmts[1]),
            Some("gos_rt_option_slot_release"),
            "a release after a copy into the holder stays"
        );
        assert_eq!(
            intrinsic_name(&body.blocks[3].stmts[0]),
            Some("gos_rt_option_slot_retain"),
            "a call destination refills the holder, so its retain stays"
        );
        assert_eq!(
            intrinsic_name(&body.blocks[3].stmts[1]),
            Some("gos_rt_option_slot_release"),
            "and so does its release"
        );
        assert!(
            matches!(
                body.blocks[0].stmts[0].kind,
                StatementKind::Assign {
                    rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                    ..
                }
            ),
            "the entry zero itself stays"
        );
    }

    #[test]
    fn elides_the_guarded_walk_of_a_holder_copied_out_of_a_parameter() {
        let mut tcx = TyCtxt::new();
        let mut body = guarded_holder_body(&mut tcx, "gos_rc_meta_copyblob_1");
        elide_borrowed_holder_rc(&mut body, &tcx, &crate::opt::CalleeParams::unknown());
        assert!(
            is_nop(&body.blocks[0].stmts[1]),
            "the copy's walk over the children should go"
        );
        assert!(
            is_nop(&body.blocks[1].stmts[0]),
            "the matching release walk should go with it"
        );
    }

    #[test]
    fn keeps_a_guarded_walk_whose_release_names_another_copy_blob() {
        let mut tcx = TyCtxt::new();
        let mut body = guarded_holder_body(&mut tcx, "gos_rc_meta_copyblob_2");
        elide_borrowed_holder_rc(&mut body, &tcx, &crate::opt::CalleeParams::unknown());
        assert_eq!(
            intrinsic_name(&body.blocks[0].stmts[1]),
            Some("gos_rt_aggr_retain_children")
        );
        assert_eq!(
            intrinsic_name(&body.blocks[1].stmts[0]),
            Some("gos_rt_aggr_release_children")
        );
    }

    /// `L2 = Copy(L1.1); option_slot_retain(L2); <mid>;
    /// L3 = result_payload(L2); aggr_retain_children(L3, meta); f(L3)` then
    /// both releases and `Return`. `L1` is a `&Outer` parameter.
    fn payload_holder_body(tcx: &mut TyCtxt, mid: Vec<Statement>) -> Body {
        let unit = tcx.unit();
        let i64_ty = tcx.int_ty(gossamer_types::IntTy::I64);
        let node = tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(11),
            substs: gossamer_types::Substs::new(),
        });
        tcx.register_aggr_copy_meta(node, "gos_rc_meta_copyblob_3");
        let opt = tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX),
            substs: gossamer_types::Substs::from_types([node]),
        });
        let outer = tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(12),
            substs: gossamer_types::Substs::new(),
        });
        tcx.register_struct_fields(gossamer_resolve::DefId::local(12), vec![i64_ty, opt]);
        let outer_ref = tcx.intern(gossamer_types::TyKind::Ref {
            mutability: gossamer_types::Mutbl::Not,
            inner: outer,
        });
        let locals = vec![
            decl(unit),      // L0 return
            decl(outer_ref), // L1 &Outer
            decl(opt),       // L2 carrier holder
            decl(node),      // L3 payload holder
            decl(i64_ty),    // L4 call result
            decl(unit),      // L5 slot retain dest
            decl(unit),      // L6 walk retain dest
            decl(unit),      // L7 walk release dest
            decl(unit),      // L8 slot release dest
            decl(opt),       // L9 spare Option
        ];
        let mut stmts = vec![
            assign(
                Place::local(Local(2)),
                Rvalue::Use(Operand::Copy(Place {
                    local: Local(1),
                    projection: vec![Projection::Field(1)],
                })),
            ),
            rc_call(5, "gos_rt_option_slot_retain", Place::local(Local(2))),
        ];
        stmts.extend(mid);
        stmts.push(assign(
            Place::local(Local(3)),
            Rvalue::CallIntrinsic {
                name: "gos_rt_result_payload",
                args: vec![Operand::Copy(Place::local(Local(2)))],
            },
        ));
        stmts.push(walk_call(
            6,
            "gos_rt_aggr_retain_children",
            3,
            "gos_rc_meta_copyblob_3",
        ));
        Body {
            name: "t".into(),
            def: None,
            arity: 1,
            locals,
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts,
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("Node::sum".into())),
                        args: vec![Operand::Copy(Place::local(Local(3)))],
                        destination: Place::local(Local(4)),
                        target: Some(BlockId(1)),
                    },
                    ..block_at(span())
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: vec![
                        walk_call(
                            7,
                            "gos_rt_aggr_release_children",
                            3,
                            "gos_rc_meta_copyblob_3",
                        ),
                        rc_call(8, "gos_rt_option_slot_release", Place::local(Local(2))),
                    ],
                    terminator: Terminator::Return,
                    ..block_at(span())
                },
            ],
            span: span(),
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        }
    }

    #[test]
    fn elides_both_shares_of_a_payload_extracted_out_of_a_borrowed_carrier() {
        let mut tcx = TyCtxt::new();
        let mut body = payload_holder_body(&mut tcx, vec![]);
        elide_borrowed_holder_rc(&mut body, &tcx, &crate::opt::CalleeParams::unknown());
        assert!(is_nop(&body.blocks[0].stmts[1]), "the slot retain should go");
        assert!(is_nop(&body.blocks[0].stmts[3]), "the walk retain should go");
        assert!(
            is_nop(&body.blocks[1].stmts[0]),
            "the walk release should go"
        );
        assert!(
            is_nop(&body.blocks[1].stmts[1]),
            "the slot release should go"
        );
    }

    #[test]
    fn keeps_both_shares_when_the_carrier_slot_is_replaced() {
        let mut tcx = TyCtxt::new();
        // `L1.1 = Copy(L9)` replaces the carrier the holder copied before the
        // payload is read, so neither share is redundant.
        let overwrite = assign(
            Place {
                local: Local(1),
                projection: vec![Projection::Field(1)],
            },
            Rvalue::Use(Operand::Copy(Place::local(Local(9)))),
        );
        let mut body = payload_holder_body(&mut tcx, vec![overwrite]);
        elide_borrowed_holder_rc(&mut body, &tcx, &crate::opt::CalleeParams::unknown());
        assert_eq!(
            intrinsic_name(&body.blocks[0].stmts[1]),
            Some("gos_rt_option_slot_retain")
        );
        assert_eq!(
            intrinsic_name(&body.blocks[1].stmts[1]),
            Some("gos_rt_option_slot_release")
        );
    }

    /// The walk shape: `L2` (the cursor) is written from the parameter and
    /// from `L3`, `L3` from the payload `L4` extracts out of `L5`, and `L5` is
    /// copied back out of `L2`. No member has a definition the others do not
    /// feed, so only the set has one owner outside it.
    fn cursor_class_body(tcx: &mut TyCtxt, mid: Vec<Statement>) -> Body {
        let unit = tcx.unit();
        let i64_ty = tcx.int_ty(gossamer_types::IntTy::I64);
        let node = tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(21),
            substs: gossamer_types::Substs::new(),
        });
        tcx.register_aggr_copy_meta(node, "gos_rc_meta_copyblob_9");
        let opt = tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(u32::MAX),
            substs: gossamer_types::Substs::from_types([node]),
        });
        tcx.register_struct_fields(gossamer_resolve::DefId::local(21), vec![i64_ty, opt]);
        let meta = "gos_rc_meta_copyblob_9";
        let locals = vec![
            decl(unit),   // L0 return
            decl(node),   // L1 by-value parameter
            decl(node),   // L2 cursor
            decl(node),   // L3 unwrapped child
            decl(opt),    // L4 the child slot
            decl(opt),    // L5 spare Option
            decl(unit),   // L6..L11 accounting destinations
            decl(unit),
            decl(unit),
            decl(unit),
            decl(unit),
            decl(unit),
            decl(i64_ty), // L12 loop guard
        ];
        // bb0: seed the cursor from the parameter.
        let mut bb0 = vec![
            copy(2, 1),
            walk_call(6, "gos_rt_aggr_retain_children", 2, meta),
        ];
        bb0.extend(mid);
        // bb1: read the cursor's slot, unwrap it, and rebind the cursor.
        let bb1 = vec![
            rc_call(7, "gos_rt_option_slot_release", Place::local(Local(4))),
            assign(
                Place::local(Local(4)),
                Rvalue::Use(Operand::Copy(Place {
                    local: Local(2),
                    projection: vec![Projection::Field(1)],
                })),
            ),
            rc_call(8, "gos_rt_option_slot_retain", Place::local(Local(4))),
            assign(
                Place::local(Local(3)),
                Rvalue::CallIntrinsic {
                    name: "gos_rt_result_payload",
                    args: vec![Operand::Copy(Place::local(Local(4)))],
                },
            ),
            walk_call(9, "gos_rt_aggr_retain_children", 3, meta),
            walk_call(10, "gos_rt_aggr_release_children", 2, meta),
            copy(2, 3),
            walk_call(11, "gos_rt_aggr_retain_children", 2, meta),
        ];
        Body {
            name: "t".into(),
            def: None,
            arity: 1,
            locals,
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: bb0,
                    terminator: Terminator::Goto {
                        target: BlockId(1),
                    },
                    ..block_at(span())
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: bb1,
                    terminator: Terminator::SwitchInt {
                        discriminant: Operand::Copy(Place::local(Local(12))),
                        arms: vec![(0, BlockId(2))],
                        default: BlockId(1),
                    },
                    ..block_at(span())
                },
                BasicBlock {
                    id: BlockId(2),
                    stmts: vec![
                        walk_call(6, "gos_rt_aggr_release_children", 2, meta),
                        walk_call(7, "gos_rt_aggr_release_children", 3, meta),
                        rc_call(8, "gos_rt_option_slot_release", Place::local(Local(4))),
                    ],
                    terminator: Terminator::Return,
                    ..block_at(span())
                },
            ],
            span: span(),
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        }
    }

    #[test]
    fn elides_every_share_in_a_cursor_class_rooted_at_a_parameter() {
        let mut tcx = TyCtxt::new();
        let mut body = cursor_class_body(&mut tcx, vec![]);
        elide_borrowed_holder_rc(&mut body, &tcx, &crate::opt::CalleeParams::unknown());
        let live: Vec<&str> = body
            .blocks
            .iter()
            .flat_map(|b| b.stmts.iter().filter_map(intrinsic_name))
            .filter(|name| !crate::opt::extracts_carrier_payload(name))
            .collect();
        assert!(
            live.is_empty(),
            "every member's accounting should go, left: {live:?}"
        );
    }

    #[test]
    fn keeps_a_cursor_class_whose_root_is_written_inside_the_walk() {
        let mut tcx = TyCtxt::new();
        // A bare write of the root replaces the tree the whole class views.
        let overwrite = copy(1, 3);
        let mut body = cursor_class_body(&mut tcx, vec![overwrite]);
        elide_borrowed_holder_rc(&mut body, &tcx, &crate::opt::CalleeParams::unknown());
        let live: Vec<&str> = body
            .blocks
            .iter()
            .flat_map(|b| b.stmts.iter().filter_map(intrinsic_name))
            .collect();
        assert!(
            live.contains(&"gos_rt_aggr_retain_children"),
            "the class must keep its shares, left: {live:?}"
        );
    }

    #[test]
    fn elides_field_share_of_a_struct_holder_read_through_a_reference() {
        let mut tcx = TyCtxt::new();
        let mut body = field_holder_body(&mut tcx, vec![]);
        elide_borrowed_holder_rc(&mut body, &tcx, &crate::opt::CalleeParams::unknown());
        assert!(
            is_nop(&body.blocks[0].stmts[1]),
            "the copy's share of the Vec field should go"
        );
        assert!(
            is_nop(&body.blocks[1].stmts[0]),
            "the matching field release should go with it"
        );
    }

    #[test]
    fn keeps_field_share_when_the_holder_transfers_its_field() {
        let mut tcx = TyCtxt::new();
        let moved_field = Place { local: Local(2), projection: vec![Projection::Field(0)] };
        let clear = assign(moved_field, Rvalue::Use(Operand::Const(ConstValue::Int(0))));
        let mut body = field_holder_body(&mut tcx, vec![clear]);
        elide_borrowed_holder_rc(&mut body, &tcx, &crate::opt::CalleeParams::unknown());
        assert_eq!(intrinsic_name(&body.blocks[0].stmts[1]), Some("gos_rt_vec_retain"));
        assert_eq!(intrinsic_name(&body.blocks[1].stmts[0]), Some("gos_rt_vec_free"));
    }

    #[test]
    fn keeps_field_share_when_the_source_field_is_replaced() {
        let mut tcx = TyCtxt::new();
        // `L1.0 = Copy(L6)` replaces the struct the holder copied before the
        // call reads it, so the copy's own share is what keeps the Vec alive.
        let overwrite = assign(
            Place {
                local: Local(1),
                projection: vec![Projection::Field(0)],
            },
            Rvalue::Use(Operand::Copy(Place::local(Local(6)))),
        );
        let mut body = field_holder_body(&mut tcx, vec![overwrite]);
        elide_borrowed_holder_rc(&mut body, &tcx, &crate::opt::CalleeParams::unknown());
        assert_eq!(
            intrinsic_name(&body.blocks[0].stmts[1]),
            Some("gos_rt_vec_retain")
        );
        assert_eq!(
            intrinsic_name(&body.blocks[1].stmts[0]),
            Some("gos_rt_vec_free")
        );
    }

    #[test]
    fn elides_share_of_holder_whose_read_is_an_element_store() {
        let mut tcx = TyCtxt::new();
        let mut body = holder_body(&mut tcx, vec![]);
        let unit = tcx.unit();
        body.locals.push(decl(unit)); // L7: the store's unit destination
        body.blocks[0].terminator = Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_rt_vec_set_i64".into())),
            args: vec![
                Operand::Copy(Place::local(Local(2))),
                Operand::Copy(Place::local(Local(3))),
                Operand::Copy(Place::local(Local(3))),
            ],
            destination: Place::local(Local(7)),
            target: Some(BlockId(1)),
        };
        elide_borrowed_holder_rc(&mut body, &tcx, &crate::opt::CalleeParams::unknown());
        assert!(
            is_nop(&body.blocks[0].stmts[1]),
            "an element store leaves the receiver's count alone, so the retain should go"
        );
        assert!(
            is_nop(&body.blocks[1].stmts[0]),
            "the matching release should go with it"
        );
    }

    #[test]
    fn keeps_share_of_holder_written_through_before_its_read() {
        let mut tcx = TyCtxt::new();
        // A push through the holder changes the structure the chain aliases,
        // so the later read is not covered by the source's own share.
        let push = assign(
            Place::local(Local(5)),
            Rvalue::CallIntrinsic {
                name: "gos_rt_vec_push",
                args: vec![
                    Operand::Copy(Place::local(Local(2))),
                    Operand::Copy(Place::local(Local(3))),
                ],
            },
        );
        let mut body = holder_body(&mut tcx, vec![push]);
        elide_borrowed_holder_rc(&mut body, &tcx, &crate::opt::CalleeParams::unknown());
        assert_eq!(
            intrinsic_name(&body.blocks[0].stmts[1]),
            Some("gos_rt_vec_retain")
        );
    }

    #[test]
    fn keeps_share_of_holder_passed_to_a_consuming_helper() {
        let mut tcx = TyCtxt::new();
        let mut body = holder_body(&mut tcx, vec![]);
        body.blocks[0].terminator = Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_rt_vec_push".into())),
            args: vec![
                Operand::Copy(Place::local(Local(6))),
                Operand::Copy(Place::local(Local(2))),
            ],
            destination: Place::local(Local(3)),
            target: Some(BlockId(1)),
        };
        elide_borrowed_holder_rc(&mut body, &tcx, &crate::opt::CalleeParams::unknown());
        assert_eq!(intrinsic_name(&body.blocks[0].stmts[1]), Some("gos_rt_vec_retain"));
    }

    #[test]
    fn cancels_tight_nonescaping_pair() {
        let mut tcx = TyCtxt::new();
        let mut body = body_with(&mut tcx, vec![], vec![], vec![]);
        elide_redundant_rc_pairs(&mut body, &tcx);
        let stmts = &body.blocks[0].stmts;
        // retain at index 1, release at index 2 are both cancelled.
        assert!(
            is_nop(&stmts[1]),
            "retain should be cancelled: {:?}",
            stmts[1].kind
        );
        assert!(
            is_nop(&stmts[2]),
            "release should be cancelled: {:?}",
            stmts[2].kind
        );
    }

    #[test]
    fn cancels_retain_copy_release_spelling_of_a_move() {
        let mut tcx = TyCtxt::new();
        // `retain(L1); L3 = L1; release(L1)` with nothing reading `L1` just
        // before the retain: the copy takes `L1`'s share.
        let mut body = body_with(&mut tcx, vec![copy(3, 2)], vec![copy(3, 1)], vec![]);
        elide_redundant_rc_pairs(&mut body, &tcx);
        let names: Vec<Option<&str>> = body.blocks[0].stmts.iter().map(intrinsic_name).collect();
        assert!(
            !names.contains(&Some("gos_rt_rc_retain")) && !names.contains(&Some("gos_rt_rc_release")),
            "the copy moves the share, so both ops go: {names:?}"
        );
    }

    #[test]
    fn keeps_pair_when_the_read_after_the_retain_is_not_a_copy() {
        let mut tcx = TyCtxt::new();
        let read = rc_call(3, "gos_rt_str_len", Place::local(Local(1)));
        let mut body = body_with(&mut tcx, vec![copy(3, 2)], vec![read], vec![]);
        elide_redundant_rc_pairs(&mut body, &tcx);
        let names: Vec<Option<&str>> = body.blocks[0].stmts.iter().map(intrinsic_name).collect();
        assert!(
            names.contains(&Some("gos_rt_rc_retain")) && names.contains(&Some("gos_rt_rc_release")),
            "a helper may read the count, so the pair stays: {names:?}"
        );
    }

    #[test]
    fn keeps_pair_when_value_used_between() {
        let mut tcx = TyCtxt::new();
        // `L3 = Copy(L1)` between the retain and the release reads `x`,
        // so the bracket is not tight - both ops are preserved.
        let mut body = body_with(&mut tcx, vec![], vec![copy(3, 1)], vec![]);
        elide_redundant_rc_pairs(&mut body, &tcx);
        let names: Vec<Option<&str>> = body.blocks[0].stmts.iter().map(intrinsic_name).collect();
        assert!(
            names.contains(&Some("gos_rt_rc_retain")) && names.contains(&Some("gos_rt_rc_release")),
            "pair must be kept when the value is used between retain and release"
        );
    }

    #[test]
    fn keeps_pair_when_value_live_after_release() {
        let mut tcx = TyCtxt::new();
        // `L3 = Copy(L1)` after the release keeps `x` live, so the
        // forward-liveness guard preserves both ops.
        let mut body = body_with(&mut tcx, vec![], vec![], vec![copy(3, 1)]);
        elide_redundant_rc_pairs(&mut body, &tcx);
        let names: Vec<Option<&str>> = body.blocks[0].stmts.iter().map(intrinsic_name).collect();
        assert!(
            names.contains(&Some("gos_rt_rc_retain")) && names.contains(&Some("gos_rt_rc_release")),
            "pair must be kept when the value is read after the release"
        );
    }

    #[test]
    fn keeps_field_projection_release() {
        let mut tcx = TyCtxt::new();
        // A field-projected release arg (`x.0`) is never a bare-local
        // pair: the aggregate-teardown accounting must be left intact.
        let mut body = body_with(&mut tcx, vec![], vec![], vec![]);
        if let StatementKind::Assign {
            rvalue: Rvalue::CallIntrinsic { args, .. },
            ..
        } = &mut body.blocks[0].stmts[2].kind
        {
            args[0] = Operand::Copy(Place {
                local: Local(1),
                projection: vec![Projection::Field(0)],
            });
        }
        elide_redundant_rc_pairs(&mut body, &tcx);
        assert!(
            !is_nop(&body.blocks[0].stmts[1]),
            "retain must be kept when the release is field-projected"
        );
    }

    #[test]
    fn cancels_value_moved_into_returned_holder() {
        let mut tcx = TyCtxt::new();
        // `x` (Local 1) is moved into the holder (`holder = Copy(x)`, the
        // forwarding use) and the holder is then returned (`L0 =
        // Copy(holder)`), so `x` transitively escapes the function. `x`
        // itself is dead after the release and not goroutine-shared, so
        // the move into the surviving holder is a pure ownership transfer
        // and the pair cancels. This is the binary-trees case: a child
        // moved into a returned node. The pair was previously kept because
        // the escape gate flagged the transitive escape.
        let mut body = body_with(&mut tcx, vec![], vec![], vec![copy(0, 2)]);
        elide_redundant_rc_pairs(&mut body, &tcx);
        assert!(
            is_nop(&body.blocks[0].stmts[1]),
            "retain should be cancelled for a value moved into a returned holder: {:?}",
            body.blocks[0].stmts[1].kind
        );
        assert!(
            is_nop(&body.blocks[0].stmts[2]),
            "release should be cancelled for a value moved into a returned holder: {:?}",
            body.blocks[0].stmts[2].kind
        );
    }

    #[test]
    fn keeps_goroutine_shared_value() {
        let mut tcx = TyCtxt::new();
        // `x` (Local 1) is marked shared (it crosses a goroutine
        // boundary), so another goroutine may concurrently adjust its
        // count and the balanced pair is load-bearing for the atomic
        // protocol - both ops must be preserved.
        let mut body = body_with(&mut tcx, vec![], vec![], vec![]);
        body.blocks[0]
            .stmts
            .push(rc_call(4, "gos_rt_rc_mark_shared", Place::local(Local(1))));
        elide_redundant_rc_pairs(&mut body, &tcx);
        let names: Vec<Option<&str>> = body.blocks[0].stmts.iter().map(intrinsic_name).collect();
        assert!(
            names.contains(&Some("gos_rt_rc_retain")) && names.contains(&Some("gos_rt_rc_release")),
            "pair must be kept for a goroutine-shared value"
        );
    }

    /// Builds a `for i in 0..len(xs)` loop over an `[i64]` vec that reads
    /// `xs[i]`, matching the lowerer's post-optimise shape, and returns
    /// the body plus a `TyCtxt`.
    fn counted_loop_body(tcx: &mut TyCtxt) -> Body {
        use gossamer_types::IntTy;
        let unit = tcx.unit();
        let i64t = tcx.int_ty(IntTy::I64);
        let slice = tcx.intern(gossamer_types::TyKind::Slice(i64t));
        let boolt = tcx.intern(gossamer_types::TyKind::Bool);
        // L0 ret(unit), L1 xs(slice), L2 bound, L3 counter, L4 cmp(bool),
        // L5 idx, L6 elem, L7 unit
        let locals = [unit, slice, i64t, i64t, boolt, i64t, i64t, unit].map(decl).to_vec();
        let sp = span();
        let call = |callee: &str, args: Vec<Operand>, dst: u32, target: u32| Terminator::Call {
            callee: Operand::Const(ConstValue::Str(callee.to_string())),
            args,
            destination: Place::local(Local(dst)),
            target: Some(BlockId(target)),
        };
        let blocks = vec![
            // bb0: bound = len(xs); init counter = 0
            BasicBlock {
                id: BlockId(0),
                stmts: vec![assign(
                    Place::local(Local(3)),
                    Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                )],
                terminator: call(
                    "gos_rt_vec_len",
                    vec![Operand::Copy(Place::local(Local(1)))],
                    2,
                    1,
                ),
                ..block_at(sp)
            },
            // bb1 header: cmp = counter < bound; switch
            BasicBlock {
                id: BlockId(1),
                stmts: vec![assign(
                    Place::local(Local(4)),
                    Rvalue::BinaryOp {
                        op: BinOp::Lt,
                        lhs: Operand::Copy(Place::local(Local(3))),
                        rhs: Operand::Copy(Place::local(Local(2))),
                    },
                )],
                terminator: Terminator::SwitchInt {
                    discriminant: Operand::Copy(Place::local(Local(4))),
                    arms: vec![(0, BlockId(3))],
                    default: BlockId(2),
                },
                ..block_at(sp)
            },
            // bb2 body: idx = counter; elem = xs[idx]; -> latch via call target
            BasicBlock {
                id: BlockId(2),
                stmts: vec![copy(5, 3)],
                terminator: call(
                    "gos_rt_vec_get_i64",
                    vec![
                        Operand::Copy(Place::local(Local(1))),
                        Operand::Copy(Place::local(Local(5))),
                    ],
                    6,
                    4,
                ),
                ..block_at(sp)
            },
            // bb3 exit
            BasicBlock {
                id: BlockId(3),
                stmts: vec![],
                terminator: Terminator::Return,
                ..block_at(sp)
            },
            // bb4 latch: counter += 1; goto header
            BasicBlock {
                id: BlockId(4),
                stmts: vec![assign(
                    Place::local(Local(3)),
                    Rvalue::BinaryOp {
                        op: BinOp::Add,
                        lhs: Operand::Copy(Place::local(Local(3))),
                        rhs: Operand::Const(ConstValue::Int(1)),
                    },
                )],
                terminator: Terminator::Goto { target: BlockId(1) },
                ..block_at(sp)
            },
        ];
        Body {
            name: "t".into(),
            def: None,
            arity: 1,
            locals,
            blocks,
            span: sp,
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        }
    }

    #[test]
    fn bounds_rewrites_counted_loop_get() {
        let mut tcx = TyCtxt::new();
        let mut body = counted_loop_body(&mut tcx);
        bounds_check_elim(&mut body, &tcx, &ProgramEffects::default());
        let Terminator::Call { callee, .. } = &body.blocks[2].terminator else {
            panic!("expected call terminator")
        };
        assert_eq!(
            callee,
            &Operand::Const(ConstValue::Str("gos_rt_vec_get_i64_unchecked".to_string())),
            "the proven in-range read should be rewritten to the unchecked callee"
        );
    }

    #[test]
    fn bounds_keeps_check_when_bound_is_not_len() {
        let mut tcx = TyCtxt::new();
        let mut body = counted_loop_body(&mut tcx);
        // Make the bound an opaque non-negative constant instead of
        // `len(xs)`: the read must stay checked.
        body.blocks[0].terminator = Terminator::Goto { target: BlockId(1) };
        body.blocks[0].stmts.push(assign(
            Place::local(Local(2)),
            Rvalue::Use(Operand::Const(ConstValue::Int(3))),
        ));
        bounds_check_elim(&mut body, &tcx, &ProgramEffects::default());
        let Terminator::Call { callee, .. } = &body.blocks[2].terminator else {
            panic!("expected call terminator")
        };
        assert_eq!(
            callee,
            &Operand::Const(ConstValue::Str("gos_rt_vec_get_i64".to_string())),
            "a bound that is not the vec's length must keep the checked read"
        );
    }

    /// `for i in 0..xs.len() { xs[i] }` with the counter stepped by `step`:
    /// the read's callee after the branch-guarded bounds proof.
    fn counted_read_callee_after_elim(step: BinOp) -> Operand {
        use gossamer_types::IntTy;
        let mut tcx = TyCtxt::new();
        let unit = tcx.unit();
        let i64t = tcx.int_ty(IntTy::I64);
        let vec_i64 = tcx.intern(gossamer_types::TyKind::Vec(i64t));
        let boolt = tcx.bool_ty();
        let locals = vec![
            decl(unit),
            decl(vec_i64), // xs
            decl(i64t),    // len
            decl(i64t),    // idx
            decl(boolt),   // cmp
            decl(i64t),    // elem
        ];
        let sp = span();
        let blocks = vec![
            BasicBlock {
                id: BlockId(0),
                stmts: vec![assign(
                    Place::local(Local(3)),
                    Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                )],
                terminator: Terminator::Call {
                    callee: Operand::Const(ConstValue::Str("gos_rt_vec_len".to_string())),
                    args: vec![Operand::Copy(Place::local(Local(1)))],
                    destination: Place::local(Local(2)),
                    target: Some(BlockId(1)),
                },
                ..block_at(sp)
            },
            BasicBlock {
                id: BlockId(1),
                stmts: vec![assign(
                    Place::local(Local(4)),
                    Rvalue::BinaryOp {
                        op: BinOp::Lt,
                        lhs: Operand::Copy(Place::local(Local(3))),
                        rhs: Operand::Copy(Place::local(Local(2))),
                    },
                )],
                terminator: Terminator::SwitchInt {
                    discriminant: Operand::Copy(Place::local(Local(4))),
                    arms: vec![(0, BlockId(4))],
                    default: BlockId(2),
                },
                ..block_at(sp)
            },
            BasicBlock {
                id: BlockId(2),
                stmts: vec![],
                terminator: Terminator::Call {
                    callee: Operand::Const(ConstValue::Str("gos_rt_vec_get_i64".to_string())),
                    args: vec![
                        Operand::Copy(Place::local(Local(1))),
                        Operand::Copy(Place::local(Local(3))),
                    ],
                    destination: Place::local(Local(5)),
                    target: Some(BlockId(3)),
                },
                ..block_at(sp)
            },
            BasicBlock {
                id: BlockId(3),
                stmts: vec![assign(
                    Place::local(Local(3)),
                    Rvalue::BinaryOp {
                        op: step,
                        lhs: Operand::Copy(Place::local(Local(3))),
                        rhs: Operand::Const(ConstValue::Int(1)),
                    },
                )],
                terminator: Terminator::Goto { target: BlockId(1) },
                ..block_at(sp)
            },
            BasicBlock {
                id: BlockId(4),
                stmts: vec![],
                terminator: Terminator::Return,
                ..block_at(sp)
            },
        ];
        let mut body = Body {
            name: "counted".into(),
            def: None,
            arity: 1,
            locals,
            blocks,
            span: sp,
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        };
        local_branch_bounds_check_elim(&mut body, &tcx, &ProgramEffects::default());
        let Terminator::Call { callee, .. } = &body.blocks[2].terminator else {
            panic!("expected call terminator")
        };
        callee.clone()
    }

    #[test]
    fn a_counted_read_is_unchecked_whether_its_counter_steps_checked_or_wrapping() {
        let unchecked = Operand::Const(ConstValue::Str("gos_rt_vec_get_i64_unchecked".to_string()));
        assert_eq!(counted_read_callee_after_elim(BinOp::Add), unchecked);
        assert_eq!(
            counted_read_callee_after_elim(BinOp::WrappingAdd),
            unchecked,
            "a counter the overflow proof made wrapping is still a counter"
        );
    }

    #[test]
    fn bounds_rewrites_direct_branch_guarded_get() {
        use gossamer_types::IntTy;
        let mut tcx = TyCtxt::new();
        let unit = tcx.unit();
        let i64t = tcx.int_ty(IntTy::I64);
        let vec_i64 = tcx.intern(gossamer_types::TyKind::Vec(i64t));
        let boolt = tcx.bool_ty();
        let locals = vec![
            decl(unit),
            decl(vec_i64), // xs
            decl(i64t),    // len
            decl(i64t),    // idx
            decl(boolt),   // cmp
            decl(i64t),    // elem
        ];
        let sp = span();
        let blocks = vec![
            BasicBlock {
                id: BlockId(0),
                stmts: vec![assign(
                    Place::local(Local(3)),
                    Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                )],
                terminator: Terminator::Call {
                    callee: Operand::Const(ConstValue::Str("gos_rt_vec_len".to_string())),
                    args: vec![Operand::Copy(Place::local(Local(1)))],
                    destination: Place::local(Local(2)),
                    target: Some(BlockId(1)),
                },
                ..block_at(sp)
            },
            BasicBlock {
                id: BlockId(1),
                stmts: vec![assign(
                    Place::local(Local(4)),
                    Rvalue::BinaryOp {
                        op: BinOp::Lt,
                        lhs: Operand::Copy(Place::local(Local(3))),
                        rhs: Operand::Copy(Place::local(Local(2))),
                    },
                )],
                terminator: Terminator::SwitchInt {
                    discriminant: Operand::Copy(Place::local(Local(4))),
                    arms: vec![(0, BlockId(3))],
                    default: BlockId(2),
                },
                ..block_at(sp)
            },
            BasicBlock {
                id: BlockId(2),
                stmts: vec![],
                terminator: Terminator::Call {
                    callee: Operand::Const(ConstValue::Str("gos_rt_vec_get_i64".to_string())),
                    args: vec![
                        Operand::Copy(Place::local(Local(1))),
                        Operand::Copy(Place::local(Local(3))),
                    ],
                    destination: Place::local(Local(5)),
                    target: Some(BlockId(3)),
                },
                ..block_at(sp)
            },
            BasicBlock {
                id: BlockId(3),
                stmts: vec![],
                terminator: Terminator::Return,
                ..block_at(sp)
            },
        ];
        let mut body = Body {
            name: "branch".into(),
            def: None,
            arity: 1,
            locals,
            blocks,
            span: sp,
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        };
        local_branch_bounds_check_elim(&mut body, &tcx, &ProgramEffects::default());
        let Terminator::Call { callee, .. } = &body.blocks[2].terminator else {
            panic!("expected call terminator")
        };
        assert_eq!(
            callee,
            &Operand::Const(ConstValue::Str("gos_rt_vec_get_i64_unchecked".to_string()))
        );
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "the regression keeps the complete branch-and-induction MIR shape visible"
    )]
    fn bounds_rewrites_unit_induction_after_branch_guard() {
        use gossamer_types::IntTy;
        let mut tcx = TyCtxt::new();
        let unit = tcx.unit();
        let i64t = tcx.int_ty(IntTy::I64);
        let vec_i64 = tcx.intern(gossamer_types::TyKind::Vec(i64t));
        let boolt = tcx.bool_ty();
        let sp = span();
        let mut body = Body {
            name: "branch_induction".into(),
            def: None,
            arity: 1,
            locals: vec![
                decl(unit),
                decl(vec_i64), // xs
                decl(i64t),    // len
                decl(i64t),    // index
                decl(boolt),   // cmp
                decl(i64t),    // element
                decl(i64t),    // increment temporary
            ],
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: vec![assign(
                        Place::local(Local(3)),
                        Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                    )],
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("gos_rt_vec_len".to_string())),
                        args: vec![Operand::Copy(Place::local(Local(1)))],
                        destination: Place::local(Local(2)),
                        target: Some(BlockId(1)),
                    },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: vec![assign(
                        Place::local(Local(4)),
                        Rvalue::BinaryOp {
                            op: BinOp::Lt,
                            lhs: Operand::Copy(Place::local(Local(3))),
                            rhs: Operand::Copy(Place::local(Local(2))),
                        },
                    )],
                    terminator: Terminator::SwitchInt {
                        discriminant: Operand::Copy(Place::local(Local(4))),
                        arms: vec![(0, BlockId(4))],
                        default: BlockId(2),
                    },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(2),
                    stmts: vec![],
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str(
                            "gos_rt_vec_get_i64".to_string(),
                        )),
                        args: vec![
                            Operand::Copy(Place::local(Local(1))),
                            Operand::Copy(Place::local(Local(3))),
                        ],
                        destination: Place::local(Local(5)),
                        target: Some(BlockId(3)),
                    },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(3),
                    stmts: vec![
                        assign(
                            Place::local(Local(6)),
                            Rvalue::BinaryOp {
                                op: BinOp::Add,
                                lhs: Operand::Copy(Place::local(Local(3))),
                                rhs: Operand::Const(ConstValue::Int(1)),
                            },
                        ),
                        copy(3, 6),
                    ],
                    terminator: Terminator::Goto { target: BlockId(1) },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(4),
                    stmts: vec![],
                    terminator: Terminator::Return,
                    ..block_at(sp)
                },
            ],
            span: sp,
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        };

        local_branch_bounds_check_elim(&mut body, &tcx, &ProgramEffects::default());
        let Terminator::Call { callee, .. } = &body.blocks[2].terminator else {
            panic!("expected call terminator")
        };
        assert_eq!(
            callee,
            &Operand::Const(ConstValue::Str("gos_rt_vec_get_i64_unchecked".to_string()))
        );

        let StatementKind::Assign {
            rvalue: Rvalue::BinaryOp { rhs, .. },
            ..
        } = &mut body.blocks[3].stmts[0].kind
        else {
            panic!("expected increment")
        };
        *rhs = Operand::Const(ConstValue::Int(2));
        if let Terminator::Call { callee, .. } = &mut body.blocks[2].terminator {
            *callee = Operand::Const(ConstValue::Str("gos_rt_vec_get_i64".to_string()));
        }
        local_branch_bounds_check_elim(&mut body, &tcx, &ProgramEffects::default());
        assert!(matches!(
            &body.blocks[2].terminator,
            Terminator::Call {
                callee: Operand::Const(ConstValue::Str(name)),
                ..
            } if name == "gos_rt_vec_get_i64"
        ));
    }

    #[test]
    fn bounds_rewrites_zero_index_after_len_positive_guard() {
        use gossamer_types::IntTy;
        let mut tcx = TyCtxt::new();
        let unit = tcx.unit();
        let i64t = tcx.int_ty(IntTy::I64);
        let vec_i64 = tcx.intern(gossamer_types::TyKind::Vec(i64t));
        let boolt = tcx.bool_ty();
        let sp = span();
        let mut body = Body {
            name: "len_positive_zero".into(),
            def: None,
            arity: 1,
            locals: vec![
                decl(unit),
                decl(vec_i64), // xs
                decl(i64t),    // len
                decl(boolt),   // len > 0
                decl(i64t),    // zero index
                decl(i64t),    // element
            ],
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: vec![],
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("gos_rt_vec_len".to_string())),
                        args: vec![Operand::Copy(Place::local(Local(1)))],
                        destination: Place::local(Local(2)),
                        target: Some(BlockId(1)),
                    },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: vec![assign(
                        Place::local(Local(3)),
                        Rvalue::BinaryOp {
                            op: BinOp::Gt,
                            lhs: Operand::Copy(Place::local(Local(2))),
                            rhs: Operand::Const(ConstValue::Int(0)),
                        },
                    )],
                    terminator: Terminator::SwitchInt {
                        discriminant: Operand::Copy(Place::local(Local(3))),
                        arms: vec![(0, BlockId(3))],
                        default: BlockId(2),
                    },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(2),
                    stmts: vec![assign(
                        Place::local(Local(4)),
                        Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                    )],
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("gos_rt_vec_get_i64".to_string())),
                        args: vec![
                            Operand::Copy(Place::local(Local(1))),
                            Operand::Copy(Place::local(Local(4))),
                        ],
                        destination: Place::local(Local(5)),
                        target: Some(BlockId(3)),
                    },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(3),
                    stmts: vec![],
                    terminator: Terminator::Return,
                    ..block_at(sp)
                },
            ],
            span: sp,
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        };

        local_branch_bounds_check_elim(&mut body, &tcx, &ProgramEffects::default());
        let Terminator::Call { callee, .. } = &body.blocks[2].terminator else {
            panic!("expected call terminator")
        };
        assert_eq!(
            callee,
            &Operand::Const(ConstValue::Str("gos_rt_vec_get_i64_unchecked".to_string()))
        );
    }

    #[test]
    #[allow(clippy::too_many_lines, reason = "one test whose length is the chain it walks")]
    fn bounds_fact_flows_through_straight_line_access_chain() {
        use gossamer_types::IntTy;
        let mut tcx = TyCtxt::new();
        let unit = tcx.unit();
        let i64t = tcx.int_ty(IntTy::I64);
        let vec_i64 = tcx.intern(gossamer_types::TyKind::Vec(i64t));
        let boolt = tcx.bool_ty();
        let sp = span();
        let mut body = Body {
            name: "branch_chain".into(),
            def: None,
            arity: 1,
            locals: vec![
                decl(unit),
                decl(vec_i64), // xs
                decl(i64t),    // len
                decl(i64t),    // idx
                decl(boolt),   // cmp
                decl(i64t),    // first
                decl(i64t),    // second
            ],
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: vec![assign(
                        Place::local(Local(3)),
                        Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                    )],
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("gos_rt_vec_len".to_string())),
                        args: vec![Operand::Copy(Place::local(Local(1)))],
                        destination: Place::local(Local(2)),
                        target: Some(BlockId(1)),
                    },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: vec![assign(
                        Place::local(Local(4)),
                        Rvalue::BinaryOp {
                            op: BinOp::Lt,
                            lhs: Operand::Copy(Place::local(Local(3))),
                            rhs: Operand::Copy(Place::local(Local(2))),
                        },
                    )],
                    terminator: Terminator::SwitchInt {
                        discriminant: Operand::Copy(Place::local(Local(4))),
                        arms: vec![(0, BlockId(5))],
                        default: BlockId(2),
                    },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(2),
                    stmts: vec![],
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("gos_rt_vec_get_i64".to_string())),
                        args: vec![
                            Operand::Copy(Place::local(Local(1))),
                            Operand::Copy(Place::local(Local(3))),
                        ],
                        destination: Place::local(Local(5)),
                        target: Some(BlockId(3)),
                    },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(3),
                    stmts: vec![],
                    terminator: Terminator::Goto { target: BlockId(4) },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(4),
                    stmts: vec![],
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("gos_rt_vec_get_i64".to_string())),
                        args: vec![
                            Operand::Copy(Place::local(Local(1))),
                            Operand::Copy(Place::local(Local(3))),
                        ],
                        destination: Place::local(Local(6)),
                        target: Some(BlockId(5)),
                    },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(5),
                    stmts: vec![],
                    terminator: Terminator::Return,
                    ..block_at(sp)
                },
            ],
            span: sp,
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        };

        local_branch_bounds_check_elim(&mut body, &tcx, &ProgramEffects::default());
        for block in [&body.blocks[2], &body.blocks[4]] {
            assert!(matches!(
                &block.terminator,
                Terminator::Call {
                    callee: Operand::Const(ConstValue::Str(name)),
                    ..
                } if name == "gos_rt_vec_get_i64_unchecked"
            ));
        }
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "synthetic MIR fixture needs explicit block structure"
    )]
    fn fuse_slice_parse_ranges_rewrites_parse_only_slice() {
        use gossamer_types::IntTy;
        let mut tcx = TyCtxt::new();
        let unit = tcx.unit();
        let i64t = tcx.int_ty(IntTy::I64);
        let string = tcx.string_ty();
        let result = tcx.intern(gossamer_types::TyKind::Tuple(vec![i64t, i64t]));
        let locals = vec![
            decl(unit),   // 0 return
            decl(string), // 1 input
            decl(i64t),   // 2 start
            decl(i64t),   // 3 end
            decl(result), // 4 slice result
            decl(i64t),   // 5 temp payload
            decl(string), // 6 unwrapped string temp
            decl(result), // 7 parse result
            decl(unit),   // 8 release unit
        ];
        let sp = span();
        let blocks = vec![
            BasicBlock {
                id: BlockId(0),
                stmts: vec![
                    assign(
                        Place::local(Local(6)),
                        Rvalue::Use(Operand::Const(ConstValue::Int(0))),
                    ),
                    assign(
                        Place::local(Local(2)),
                        Rvalue::Use(Operand::Const(ConstValue::Int(1))),
                    ),
                    assign(
                        Place::local(Local(3)),
                        Rvalue::Use(Operand::Const(ConstValue::Int(3))),
                    ),
                ],
                terminator: Terminator::Call {
                    callee: Operand::Const(ConstValue::Str("gos_rt_str_slice".to_string())),
                    args: vec![
                        Operand::Copy(Place::local(Local(1))),
                        Operand::Copy(Place::local(Local(2))),
                        Operand::Copy(Place::local(Local(3))),
                    ],
                    destination: Place::local(Local(4)),
                    target: Some(BlockId(1)),
                },
                ..block_at(sp)
            },
            BasicBlock {
                id: BlockId(1),
                stmts: vec![
                    assign(
                        Place::local(Local(5)),
                        Rvalue::CallIntrinsic {
                            name: "gos_rt_result_payload",
                            args: vec![Operand::Copy(Place::local(Local(4)))],
                        },
                    ),
                    assign(
                        Place::local(Local(8)),
                        Rvalue::CallIntrinsic {
                            name: "gos_rt_rc_release",
                            args: vec![Operand::Copy(Place::local(Local(6)))],
                        },
                    ),
                    copy(6, 5),
                ],
                terminator: Terminator::Call {
                    callee: Operand::Const(ConstValue::Str("gos_rt_strconv_parse_i64".to_string())),
                    args: vec![Operand::Copy(Place::local(Local(6)))],
                    destination: Place::local(Local(7)),
                    target: Some(BlockId(2)),
                },
                ..block_at(sp)
            },
            BasicBlock {
                id: BlockId(2),
                stmts: vec![assign(
                    Place::local(Local(8)),
                    Rvalue::CallIntrinsic {
                        name: "gos_rt_rc_release",
                        args: vec![Operand::Copy(Place::local(Local(6)))],
                    },
                )],
                terminator: Terminator::Return,
                ..block_at(sp)
            },
        ];
        let mut body = Body {
            name: "parse".into(),
            def: None,
            arity: 1,
            locals,
            blocks,
            span: sp,
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        };

        fuse_slice_parse_ranges(&mut body);

        assert!(matches!(
            body.blocks[0].terminator,
            Terminator::Goto { target: BlockId(1) }
        ));
        assert!(is_nop(&body.blocks[1].stmts[2]));
        let Terminator::Call { callee, args, .. } = &body.blocks[1].terminator else {
            panic!("expected parse call")
        };
        assert_eq!(
            callee,
            &Operand::Const(ConstValue::Str(
                "gos_rt_strconv_parse_i64_range".to_string()
            ))
        );
        assert_eq!(
            args,
            &vec![
                Operand::Copy(Place::local(Local(1))),
                Operand::Copy(Place::local(Local(2))),
                Operand::Copy(Place::local(Local(3))),
            ]
        );
    }

    #[test]
    fn reserve_vecs_rewrites_counted_push_loop_constructor() {
        let mut body = counted_push_loop_body();

        reserve_vecs_for_counted_push_loops(&mut body);

        let Terminator::Call { callee, args, .. } = &body.blocks[0].terminator else {
            panic!("expected constructor call")
        };
        assert!(
            matches!(callee, Operand::Const(ConstValue::Str(name)) if name == "gos_rt_vec_with_capacity")
        );
        assert_eq!(args.len(), 2);
        assert!(matches!(
            args[1],
            Operand::Copy(Place {
                local: Local(3),
                projection: _
            })
        ));
    }

    /// `v = Vec::new(); while i < n { v.push(x); i += 1 }` over word locals.
    fn counted_push_loop_body() -> Body {
        let mut tcx = TyCtxt::new();
        let unit = tcx.unit();
        let i64_ty = tcx.int_ty(gossamer_types::IntTy::I64);
        let locals = vec![
            decl(unit),   // L0 return
            decl(i64_ty), // L1 vec handle in this synthetic test
            decl(i64_ty), // L2 counter
            decl(i64_ty), // L3 bound
            decl(i64_ty), // L4 cond
            decl(i64_ty), // L5 value
            decl(unit),   // L6 push result
        ];
        let sp = span();
        Body {
            name: "reserve".into(),
            def: None,
            arity: 3,
            locals,
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: vec![],
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("Vec::new".to_string())),
                        args: vec![Operand::Const(ConstValue::Int(8))],
                        destination: Place::local(Local(1)),
                        target: Some(BlockId(1)),
                    },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: vec![assign(
                        Place::local(Local(4)),
                        Rvalue::BinaryOp {
                            op: BinOp::Lt,
                            lhs: Operand::Copy(Place::local(Local(2))),
                            rhs: Operand::Copy(Place::local(Local(3))),
                        },
                    )],
                    terminator: Terminator::SwitchInt {
                        discriminant: Operand::Copy(Place::local(Local(4))),
                        arms: vec![(0, BlockId(4))],
                        default: BlockId(2),
                    },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(2),
                    stmts: vec![],
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("gos_rt_vec_push".to_string())),
                        args: vec![
                            Operand::Copy(Place::local(Local(1))),
                            Operand::Copy(Place::local(Local(5))),
                        ],
                        destination: Place::local(Local(6)),
                        target: Some(BlockId(3)),
                    },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(3),
                    stmts: vec![assign(
                        Place::local(Local(2)),
                        Rvalue::BinaryOp {
                            op: BinOp::Add,
                            lhs: Operand::Copy(Place::local(Local(2))),
                            rhs: Operand::Const(ConstValue::Int(1)),
                        },
                    )],
                    terminator: Terminator::Goto { target: BlockId(1) },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(4),
                    stmts: vec![],
                    terminator: Terminator::Return,
                    ..block_at(sp)
                },
            ],
            span: sp,
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        }
    }

    #[test]
    fn exact_reserve_requires_one_push_on_every_loop_path() {
        let mut tcx = TyCtxt::new();
        let unit = tcx.unit();
        let sp = span();
        let push = |target| Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_rt_vec_push".to_string())),
            args: vec![
                Operand::Copy(Place::local(Local(1))),
                Operand::Const(ConstValue::Int(1)),
            ],
            destination: Place::local(Local(2)),
            target: Some(target),
        };
        let mut body = Body {
            name: "one_push".into(),
            def: None,
            arity: 0,
            locals: vec![decl(unit), decl(unit), decl(unit)],
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: vec![],
                    terminator: push(BlockId(1)),
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: vec![],
                    terminator: Terminator::Goto { target: BlockId(2) },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(2),
                    stmts: vec![],
                    terminator: Terminator::Return,
                    ..block_at(sp)
                },
            ],
            span: sp,
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        };
        assert!(loop_body_has_exactly_one_vec_push(
            &body,
            BlockId(0),
            BlockId(2),
            Local(1)
        ));

        body.blocks[0].terminator = Terminator::SwitchInt {
            discriminant: Operand::Const(ConstValue::Bool(false)),
            arms: vec![(0, BlockId(2))],
            default: BlockId(1),
        };
        assert!(!loop_body_has_exactly_one_vec_push(
            &body,
            BlockId(0),
            BlockId(2),
            Local(1)
        ));

        body.blocks[0].terminator = push(BlockId(1));
        body.blocks[1].terminator = push(BlockId(2));
        assert!(!loop_body_has_exactly_one_vec_push(
            &body,
            BlockId(0),
            BlockId(2),
            Local(1)
        ));
    }

    #[test]
    fn reserve_vecs_skips_bounds_computed_after_constructor() {
        let mut body = late_bound_push_loop_body();

        reserve_vecs_for_counted_push_loops(&mut body);

        let Terminator::Call { callee, args, .. } = &body.blocks[0].terminator else {
            panic!("expected constructor call")
        };
        assert!(matches!(callee, Operand::Const(ConstValue::Str(name)) if name == "Vec::new"));
        assert_eq!(args.len(), 1);
    }

    /// A counted push loop whose bound is assigned after the constructor.
    fn late_bound_push_loop_body() -> Body {
        let mut tcx = TyCtxt::new();
        let unit = tcx.unit();
        let i64_ty = tcx.int_ty(gossamer_types::IntTy::I64);
        let locals = vec![
            decl(unit),   // L0 return
            decl(i64_ty), // L1 vec
            decl(i64_ty), // L2 counter
            decl(i64_ty), // L3 bound, assigned after constructor
            decl(i64_ty), // L4 cond
            decl(i64_ty), // L5 value
            decl(unit),   // L6 push result
        ];
        let sp = span();
        Body {
            name: "reserve_skip".into(),
            def: None,
            arity: 0,
            locals,
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: vec![],
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("Vec::new".to_string())),
                        args: vec![Operand::Const(ConstValue::Int(8))],
                        destination: Place::local(Local(1)),
                        target: Some(BlockId(1)),
                    },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: vec![assign(
                        Place::local(Local(3)),
                        Rvalue::Use(Operand::Const(ConstValue::Int(10))),
                    )],
                    terminator: Terminator::Goto { target: BlockId(2) },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(2),
                    stmts: vec![assign(
                        Place::local(Local(4)),
                        Rvalue::BinaryOp {
                            op: BinOp::Lt,
                            lhs: Operand::Copy(Place::local(Local(2))),
                            rhs: Operand::Copy(Place::local(Local(3))),
                        },
                    )],
                    terminator: Terminator::SwitchInt {
                        discriminant: Operand::Copy(Place::local(Local(4))),
                        arms: vec![(0, BlockId(5))],
                        default: BlockId(3),
                    },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(3),
                    stmts: vec![],
                    terminator: Terminator::Call {
                        callee: Operand::Const(ConstValue::Str("gos_rt_vec_push".to_string())),
                        args: vec![
                            Operand::Copy(Place::local(Local(1))),
                            Operand::Copy(Place::local(Local(5))),
                        ],
                        destination: Place::local(Local(6)),
                        target: Some(BlockId(4)),
                    },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(4),
                    stmts: vec![assign(
                        Place::local(Local(2)),
                        Rvalue::BinaryOp {
                            op: BinOp::Add,
                            lhs: Operand::Copy(Place::local(Local(2))),
                            rhs: Operand::Const(ConstValue::Int(1)),
                        },
                    )],
                    terminator: Terminator::Goto { target: BlockId(2) },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(5),
                    stmts: vec![],
                    terminator: Terminator::Return,
                    ..block_at(sp)
                },
            ],
            span: sp,
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        }
    }

    #[test]
    fn reserve_bound_accepts_one_dominating_immutable_local() {
        let mut tcx = TyCtxt::new();
        let unit = tcx.unit();
        let i64_ty = tcx.int_ty(gossamer_types::IntTy::I64);
        let sp = span();
        let mut body = Body {
            name: "local_reserve_bound".into(),
            def: None,
            arity: 0,
            locals: vec![decl(unit), decl(i64_ty)],
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: vec![assign(
                        Place::local(Local(1)),
                        Rvalue::Use(Operand::Const(ConstValue::Int(10))),
                    )],
                    terminator: Terminator::Goto { target: BlockId(1) },
                    ..block_at(sp)
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: vec![],
                    terminator: Terminator::Return,
                    ..block_at(sp)
                },
            ],
            span: sp,
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        };
        let bound = Operand::Copy(Place::local(Local(1)));
        assert!(reserve_bound_available_at_entry(&body, &bound, BlockId(1)));

        body.blocks[1].stmts.push(assign(
            Place::local(Local(1)),
            Rvalue::Use(Operand::Const(ConstValue::Int(11))),
        ));
        assert!(!reserve_bound_available_at_entry(&body, &bound, BlockId(1)));
    }
    /// `x = 0; branch`. One arm defines `x` by a call, stores it into a fresh
    /// node and retains it; the other arm writes `<other>` and joins the first
    /// at a block that runs `<join>` and releases `x`.
    fn stored_share_body(tcx: &mut TyCtxt, other: Vec<Statement>, join: Vec<Statement>) -> Body {
        let unit = tcx.unit();
        let i64_ty = tcx.int_ty(gossamer_types::IntTy::I64);
        let node = tcx.intern(gossamer_types::TyKind::Adt {
            def: gossamer_resolve::DefId::local(91),
            substs: gossamer_types::Substs::new(),
        });
        tcx.register_rc_managed_enum_def(91);
        let locals = vec![
            decl(node),   // L0 return
            decl(node),   // L1 x
            decl(node),   // L2 the node x is stored into
            decl(unit),   // L3 store dest
            decl(unit),   // L4 retain dest
            decl(unit),   // L5 release dest
            decl(i64_ty), // L6 branch condition / scratch
        ];
        let call = |target: u32| Terminator::Call {
            callee: Operand::Const(ConstValue::Str("make".into())),
            args: vec![],
            destination: Place::local(Local(1)),
            target: Some(BlockId(target)),
        };
        let mut join_stmts = join;
        join_stmts.push(rc_call(5, "gos_rt_rc_release", Place::local(Local(1))));
        Body {
            name: "t".into(),
            def: None,
            arity: 0,
            locals,
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    stmts: vec![
                        assign(Place::local(Local(1)), Rvalue::Use(Operand::Const(ConstValue::Int(0)))),
                        assign(Place::local(Local(6)), Rvalue::Use(Operand::Const(ConstValue::Int(1)))),
                    ],
                    terminator: Terminator::SwitchInt {
                        discriminant: Operand::Copy(Place::local(Local(6))),
                        arms: vec![(0, BlockId(2))],
                        default: BlockId(1),
                    },
                    ..block_at(span())
                },
                BasicBlock { id: BlockId(1), terminator: call(3), ..block_at(span()) },
                BasicBlock {
                    id: BlockId(2),
                    stmts: other,
                    terminator: Terminator::Goto { target: BlockId(4) },
                    ..block_at(span())
                },
                BasicBlock {
                    id: BlockId(3),
                    stmts: vec![
                        assign(
                            Place::local(Local(2)),
                            Rvalue::CallIntrinsic {
                                name: "gos_rc_alloc_tagged",
                                args: vec![
                                    Operand::Const(ConstValue::Int(16)),
                                    Operand::Const(ConstValue::Str("m".into())),
                                ],
                            },
                        ),
                        assign(
                            Place::local(Local(3)),
                            Rvalue::CallIntrinsic {
                                name: "gos_store",
                                args: vec![
                                    Operand::Copy(Place::local(Local(2))),
                                    Operand::Const(ConstValue::Int(0)),
                                    Operand::Copy(Place::local(Local(1))),
                                ],
                            },
                        ),
                        rc_call(4, "gos_rt_rc_retain", Place::local(Local(1))),
                        copy(0, 2),
                    ],
                    terminator: Terminator::Goto { target: BlockId(4) },
                    ..block_at(span())
                },
                BasicBlock { id: BlockId(4), stmts: join_stmts, ..block_at(span()) },
            ],
            span: span(),
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        }
    }

    fn run_move_passes(body: &mut Body, tcx: &TyCtxt) {
        move_stored_rc_shares(body, tcx);
        elide_settled_guarded_walks(body);
    }

    #[test]
    fn a_share_stored_into_a_node_moves_and_its_join_release_goes() {
        let mut tcx = TyCtxt::new();
        let mut body = stored_share_body(&mut tcx, vec![], vec![]);
        run_move_passes(&mut body, &tcx);
        assert!(
            matches!(
                &body.blocks[3].stmts[2].kind,
                StatementKind::Assign { place, rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))) }
                    if place.local == Local(1)
            ),
            "the retain becomes a zero of the moved local: {:?}",
            body.blocks[3].stmts[2].kind
        );
        assert!(
            is_nop(&body.blocks[4].stmts[0]),
            "every path reaches the release with a zero word: {:?}",
            body.blocks[4].stmts[0].kind
        );
    }

    #[test]
    fn a_join_release_stays_when_another_path_holds_a_share() {
        let mut tcx = TyCtxt::new();
        // The other arm leaves `x` holding a value it owns, so the release at
        // the join still has a share to give back on that path.
        let mut body = stored_share_body(&mut tcx, vec![copy(1, 0)], vec![]);
        run_move_passes(&mut body, &tcx);
        assert_eq!(intrinsic_name(&body.blocks[4].stmts[0]), Some("gos_rt_rc_release"));
    }

    #[test]
    fn a_stored_share_stays_when_the_local_is_read_afterwards() {
        let mut tcx = TyCtxt::new();
        let read = assign(
            Place::local(Local(6)),
            Rvalue::CallIntrinsic {
                name: "gos_enum_disc_tag",
                args: vec![Operand::Copy(Place::local(Local(1)))],
            },
        );
        let mut body = stored_share_body(&mut tcx, vec![], vec![read]);
        run_move_passes(&mut body, &tcx);
        assert_eq!(intrinsic_name(&body.blocks[3].stmts[2]), Some("gos_rt_rc_retain"));
        assert_eq!(intrinsic_name(&body.blocks[4].stmts[1]), Some("gos_rt_rc_release"));
    }

    #[test]
    fn a_stored_share_stays_when_a_path_never_releases_the_local() {
        let mut tcx = TyCtxt::new();
        let mut body = stored_share_body(&mut tcx, vec![], vec![]);
        // Without a release the local's word was lent, not owned.
        body.blocks[4].stmts.clear();
        run_move_passes(&mut body, &tcx);
        assert_eq!(intrinsic_name(&body.blocks[3].stmts[2]), Some("gos_rt_rc_retain"));
    }

    /// `L1 = gos_rt_vec_with_capacity(..)` then `L2 = gos_rt_vec_clone(L1)`
    /// followed by `<after>` and a return sweep freeing both vectors.
    fn vec_clone_body(tcx: &mut TyCtxt, before: Vec<Statement>, after: Vec<Statement>) -> Body {
        let unit = tcx.unit();
        let i64_ty = tcx.int_ty(gossamer_types::IntTy::I64);
        let vec_ty = tcx.intern(gossamer_types::TyKind::Vec(i64_ty));
        let locals = vec![
            decl(unit),   // L0 return
            decl(vec_ty), // L1 source
            decl(vec_ty), // L2 copy
            decl(i64_ty), // L3 capacity / scratch
            decl(unit),   // L4 free dest
            decl(unit),   // L5 free dest
            decl(vec_ty), // L6 another vector
        ];
        let mut tail = after;
        tail.push(rc_call(4, "gos_rt_vec_free", Place::local(Local(1))));
        tail.push(rc_call(5, "gos_rt_vec_free", Place::local(Local(2))));
        let call = |name: &str, args: Vec<Operand>, dst: u32, target: u32| Terminator::Call {
            callee: Operand::Const(ConstValue::Str(name.into())),
            args,
            destination: Place::local(Local(dst)),
            target: Some(BlockId(target)),
        };
        Body {
            name: "t".into(),
            def: None,
            arity: 0,
            locals,
            blocks: vec![
                BasicBlock {
                    id: BlockId(0),
                    terminator: call(
                        "gos_rt_vec_with_capacity",
                        vec![Operand::Const(ConstValue::Int(8)), Operand::Const(ConstValue::Int(8))],
                        1,
                        1,
                    ),
                    ..block_at(span())
                },
                BasicBlock {
                    id: BlockId(1),
                    stmts: before,
                    terminator: call(
                        "gos_rt_vec_clone",
                        vec![Operand::Copy(Place::local(Local(1)))],
                        2,
                        2,
                    ),
                    ..block_at(span())
                },
                BasicBlock { id: BlockId(2), stmts: tail, ..block_at(span()) },
            ],
            span: span(),
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        }
    }

    fn is_goto(t: &Terminator) -> bool {
        matches!(t, Terminator::Goto { .. })
    }

    #[test]
    fn a_copy_of_a_vector_never_read_again_becomes_a_move() {
        let mut tcx = TyCtxt::new();
        let mut body = vec_clone_body(&mut tcx, vec![], vec![]);
        move_vec_clone_of_dead_local(&mut body, &tcx, &std::collections::HashSet::new());
        assert!(is_goto(&body.blocks[1].terminator), "{:?}", body.blocks[1].terminator);
        assert!(matches!(
            &body.blocks[1].stmts[..],
            [a, b] if matches!(&a.kind, StatementKind::Assign { place, rvalue: Rvalue::Use(Operand::Copy(src)) }
                    if place.local == Local(2) && src.local == Local(1))
                && matches!(&b.kind, StatementKind::Assign { place, rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))) }
                    if place.local == Local(1))
        ));
    }

    #[test]
    fn a_copy_stays_when_the_source_is_read_afterwards() {
        let mut tcx = TyCtxt::new();
        let read = assign(
            Place::local(Local(3)),
            Rvalue::CallIntrinsic {
                name: "gos_rt_vec_len",
                args: vec![Operand::Copy(Place::local(Local(1)))],
            },
        );
        let mut body = vec_clone_body(&mut tcx, vec![], vec![read]);
        move_vec_clone_of_dead_local(&mut body, &tcx, &std::collections::HashSet::new());
        assert!(!is_goto(&body.blocks[1].terminator));
    }

    /// `L7 = find()`, `L1 = L7.1`, and `L2 = gos_rt_vec_clone(L1)` followed by
    /// `<after>`, with `<before>` between the read and the copy.
    fn payload_clone_body(
        tcx: &mut TyCtxt,
        before: Vec<Statement>,
        after: Vec<Statement>,
    ) -> Body {
        let mut read = vec![assign(
            Place::local(Local(1)),
            Rvalue::Use(Operand::Copy(payload())),
        )];
        read.push(rc_call(4, "gos_rt_vec_retain", Place::local(Local(1))));
        read.extend(before);
        let mut body = vec_clone_body(tcx, read, after);
        let i64_ty = tcx.int_ty(gossamer_types::IntTy::I64);
        let answer = tcx.intern(gossamer_types::TyKind::Tuple(vec![i64_ty, body.locals[1].ty]));
        body.locals.push(decl(answer));
        body.blocks[0].terminator = Terminator::Call {
            callee: Operand::Const(ConstValue::Str("find".into())),
            args: vec![],
            destination: Place::local(Local(7)),
            target: Some(BlockId(1)),
        };
        body.blocks[2].stmts.push(rc_call(5, "gos_rt_vec_free", payload()));
        body
    }

    fn payload() -> Place {
        Place { local: Local(7), projection: vec![Projection::Field(1)] }
    }

    /// Whether the copy in `body` became a share of the payload.
    fn payload_is_shared(mut body: Body, tcx: &TyCtxt) -> bool {
        let user_fns = std::iter::once("find".to_string()).collect();
        share_vec_clones_of_dead_payloads(&mut body, tcx, &user_fns);
        is_goto(&body.blocks[1].terminator)
    }

    #[test]
    fn a_copy_of_an_answered_payload_never_read_again_becomes_a_share() {
        let mut tcx = TyCtxt::new();
        let body = payload_clone_body(&mut tcx, vec![], vec![]);
        assert!(payload_is_shared(body, &tcx));
    }

    #[test]
    fn a_payload_copy_stays_when_the_payload_or_its_answer_is_read() {
        let len_of = |place: Place| {
            assign(
                Place::local(Local(3)),
                Rvalue::CallIntrinsic {
                    name: "gos_rt_vec_len",
                    args: vec![Operand::Copy(place)],
                },
            )
        };
        let mut tcx = TyCtxt::new();
        for place in [Place::local(Local(1)), payload(), Place::local(Local(7))] {
            let body = payload_clone_body(&mut tcx, vec![], vec![len_of(place)]);
            assert!(!payload_is_shared(body, &tcx));
        }
        // Another name taken for the payload before the copy.
        for source in [Place::local(Local(1)), payload()] {
            let alias = assign(Place::local(Local(6)), Rvalue::Use(Operand::Copy(source)));
            let body = payload_clone_body(&mut tcx, vec![alias], vec![]);
            assert!(!payload_is_shared(body, &tcx));
        }
    }

    #[test]
    fn a_payload_copy_stays_when_no_function_of_the_program_answered_it() {
        let mut tcx = TyCtxt::new();
        let mut body = payload_clone_body(&mut tcx, vec![], vec![]);
        share_vec_clones_of_dead_payloads(&mut body, &tcx, &std::collections::HashSet::new());
        assert!(!is_goto(&body.blocks[1].terminator));
    }

    #[test]
    fn a_copy_stays_when_the_source_was_shared_with_another_name() {
        let mut tcx = TyCtxt::new();
        let mut body = vec_clone_body(&mut tcx, vec![copy(6, 1)], vec![]);
        move_vec_clone_of_dead_local(&mut body, &tcx, &std::collections::HashSet::new());
        assert!(!is_goto(&body.blocks[1].terminator));
    }

}

#[cfg(test)]
mod exit_tail_tests {
    use gossamer_lex::{SourceMap, Span};
    use gossamer_types::TyCtxt;

    use super::share_exit_tails;
    use crate::ir::{
        BasicBlock, BlockId, Body, ConstValue, Local, LocalDecl, Operand, Place, Rvalue, Statement,
        StatementKind, Terminator,
    };

    fn span() -> Span {
        let mut map = SourceMap::new();
        Span::new(map.add_file("t.gos", ""), 0, 0)
    }

    fn call(dst: u32, name: &'static str, args: Vec<Operand>) -> Statement {
        Statement {
            kind: StatementKind::Assign {
                place: Place::local(Local(dst)),
                rvalue: Rvalue::CallIntrinsic { name, args },
            },
            span: span(),
            inlined: None,
        }
    }

    fn block(id: u32, stmts: Vec<Statement>, terminator: Terminator) -> BasicBlock {
        BasicBlock {
            id: BlockId(id),
            stmts,
            terminator,
            span: span(),
            terminator_span: None,
            terminator_inlined: None,
        }
    }

    /// Two exits that each release `L1` and `L2` and then drain the cleanups
    /// the releases queued.
    fn two_draining_exits(tcx: &mut TyCtxt) -> Body {
        let unit = tcx.unit();
        let s = tcx.string_ty();
        let mut locals = vec![unit, s, s];
        locals.extend([unit; 6]);
        let exit = |id: u32, first_unit: u32| {
            let release = |dst: u32, local: u32| {
                call(
                    dst,
                    "gos_rt_rc_release",
                    vec![Operand::Copy(Place::local(Local(local)))],
                )
            };
            block(
                id,
                vec![
                    release(first_unit, 1),
                    release(first_unit + 1, 2),
                    call(first_unit + 2, "gos_rt_runtime_run_cleanups", Vec::new()),
                ],
                Terminator::Return,
            )
        };
        Body {
            name: "t".into(),
            def: None,
            arity: 0,
            locals: locals
                .into_iter()
                .map(|ty| LocalDecl {
                    ty,
                    debug_name: None,
                    mutable: false,
                    region: false,
                })
                .collect(),
            blocks: vec![
                block(
                    0,
                    Vec::new(),
                    Terminator::SwitchInt {
                        discriminant: Operand::Const(ConstValue::Int(0)),
                        arms: vec![(0, BlockId(1))],
                        default: BlockId(2),
                    },
                ),
                exit(1, 3),
                exit(2, 6),
            ],
            span: span(),
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        }
    }

    fn calls_to(body: &Body, name: &str) -> usize {
        body.blocks
            .iter()
            .flat_map(|b| &b.stmts)
            .filter(|s| {
                matches!(&s.kind, StatementKind::Assign {
                    rvalue: Rvalue::CallIntrinsic { name: n, .. }, ..
                } if *n == name)
            })
            .count()
    }

    #[test]
    fn exits_ending_in_a_cleanup_drain_share_their_releases() {
        let mut tcx = TyCtxt::new();
        let mut body = two_draining_exits(&mut tcx);
        share_exit_tails(&mut body);
        assert_eq!(calls_to(&body, "gos_rt_rc_release"), 2);
        let returning: Vec<&BasicBlock> = body
            .blocks
            .iter()
            .filter(|b| matches!(b.terminator, Terminator::Return))
            .collect();
        assert_eq!(returning.len(), 1);
        assert_eq!(calls_to(&body, "gos_rt_runtime_run_cleanups"), 1);
        let last = returning[0].stmts.last().expect("the shared exit has statements");
        assert!(matches!(&last.kind, StatementKind::Assign {
            rvalue: Rvalue::CallIntrinsic { name: "gos_rt_runtime_run_cleanups", .. }, ..
        }));
        for exit in [1, 2] {
            assert!(matches!(body.blocks[exit].terminator, Terminator::Goto { .. }));
        }
    }
}

#[cfg(test)]
mod branch_store_tests {
    use gossamer_lex::{SourceMap, Span};
    use gossamer_types::{IntTy, Mutbl, TyCtxt, TyKind};

    use super::share_stores_of_branches;
    use crate::ir::{
        BasicBlock, BinOp, BlockId, Body, ConstValue, Local, LocalDecl, Operand, Place, Rvalue,
        Statement, StatementKind, Terminator,
    };

    const XS: u32 = 1;
    const COND: u32 = 2;
    const K: u32 = 3;
    const A: u32 = 4;
    const B: u32 = 5;
    const I: u32 = 6;
    const UNIT: u32 = 7;

    fn copy(local: u32) -> Operand {
        Operand::Copy(Place::local(Local(local)))
    }

    fn step(span: Span, local: u32, op: BinOp) -> Statement {
        Statement {
            kind: StatementKind::Assign {
                place: Place::local(Local(local)),
                rvalue: Rvalue::BinaryOp {
                    op,
                    lhs: copy(local),
                    rhs: Operand::Const(ConstValue::Int(1)),
                },
            },
            span,
            inlined: None,
        }
    }

    fn store(index: u32, value: u32, target: u32) -> Terminator {
        Terminator::Call {
            callee: Operand::Const(ConstValue::Str("gos_rt_vec_set_i64".to_string())),
            args: vec![copy(XS), copy(index), copy(value)],
            destination: Place::local(Local(UNIT)),
            target: Some(BlockId(target)),
        }
    }

    /// `if cond { xs[k] = a; i op 1 } else { xs[other_index] = b }`.
    fn branch_with_stores(other_index: u32, op: BinOp) -> (Body, TyCtxt) {
        let mut tcx = TyCtxt::new();
        let int = tcx.int_ty(IntTy::I64);
        let boolean = tcx.bool_ty();
        let unit = tcx.unit();
        let vec = tcx.intern(TyKind::Vec(int));
        let vec_ref = tcx.intern(TyKind::Ref {
            mutability: Mutbl::Mut,
            inner: vec,
        });
        let mut map = SourceMap::new();
        let span = Span::new(map.add_file("t.gos", ""), 0, 0);
        let locals = [unit, vec_ref, boolean, int, int, int, int, unit]
            .map(|ty| LocalDecl {
                ty,
                debug_name: None,
                mutable: true,
                region: false,
            })
            .to_vec();
        let blocks = [
            (
                Vec::new(),
                Terminator::SwitchInt {
                    discriminant: copy(COND),
                    arms: vec![(0, BlockId(3))],
                    default: BlockId(1),
                },
            ),
            (Vec::new(), store(K, A, 2)),
            (vec![step(span, I, op)], Terminator::Goto { target: BlockId(4) }),
            (Vec::new(), store(other_index, B, 4)),
            (Vec::new(), Terminator::Return),
        ]
        .into_iter()
        .enumerate()
        .map(|(id, (stmts, terminator))| BasicBlock {
            id: BlockId(u32::try_from(id).unwrap()),
            stmts,
            terminator,
            span,
            terminator_span: None,
            terminator_inlined: None,
        })
        .collect();
        let body = Body {
            name: "put".to_string(),
            def: None,
            arity: 6,
            locals,
            blocks,
            span,
            shared_stores: Vec::new(),
            lent_slots: Vec::new(),
            view_roots: Vec::new(),
            lent_copies: Vec::new(),
            address_params: Vec::new(),
        };
        (body, tcx)
    }

    fn stores(body: &Body, wanted: &str) -> usize {
        body.blocks
            .iter()
            .filter(|block| {
                matches!(
                    &block.terminator,
                    Terminator::Call { callee: Operand::Const(ConstValue::Str(name)), .. }
                        if name == wanted
                )
            })
            .count()
    }

    #[test]
    fn stores_to_one_element_share_one_unchecked_store_and_keep_the_checked_ones() {
        let (mut body, tcx) = branch_with_stores(K, BinOp::WrappingAdd);
        share_stores_of_branches(&mut body, &tcx);
        crate::verify::debug_verify_body(&body);
        assert_eq!(stores(&body, "gos_rt_vec_set_i64_unchecked"), 1);
        assert_eq!(stores(&body, "gos_rt_vec_set_i64"), 2);
        assert_eq!(stores(&body, "gos_rt_vec_len"), 1);
    }

    #[test]
    fn stores_to_different_elements_stay_apart() {
        let (mut body, tcx) = branch_with_stores(I, BinOp::WrappingAdd);
        share_stores_of_branches(&mut body, &tcx);
        assert_eq!(stores(&body, "gos_rt_vec_set_i64_unchecked"), 0);
    }

    #[test]
    fn a_step_that_can_overflow_after_the_store_keeps_the_branch() {
        let (mut body, tcx) = branch_with_stores(K, BinOp::Add);
        share_stores_of_branches(&mut body, &tcx);
        assert_eq!(stores(&body, "gos_rt_vec_set_i64_unchecked"), 0);
    }
}
