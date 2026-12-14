use super::*;

#[test]
fn renders_display_math_between_selectable_markdown_and_keeps_code_literal() {
    let source = "[Reference][paper]\n\n$$\n\\frac{1}{2}\n$$\n\n\\[x^2\\]\n\n```tex\n$$literal$$\n```\n\n[paper]: https://example.org/paper";
    let parts = reply_parts(source, 0x27272a);
    assert_eq!(parts.len(), 4);
    assert!(
        matches!(&parts[0], ReplyPart::Markdown(markup) if markup.contains("[paper]: https://example.org/paper"))
    );
    assert!(
        matches!(&parts[1], ReplyPart::Formula { source, image } if source.as_ref() == r"\frac{1}{2}" && image.height > px(0.))
    );
    assert!(matches!(&parts[2], ReplyPart::Formula { source, .. } if source.as_ref() == "x^2"));
    assert!(matches!(&parts[3], ReplyPart::Markdown(markup) if markup.contains("$$literal$$")));
}

#[test]
fn recognizes_both_inline_delimiters_and_keeps_literal_code() {
    let source = "A **result** $x^2$ and \\(y_1\\) with `$literal$` and [a source][paper].\n\n[paper]: https://example.org/paper";
    let parts = reply_parts(source, 0x27272a);
    assert!(matches!(parts.first(), Some(ReplyPart::Inline(_))));
    assert!(matches!(
        reply_parts("`$literal$`", 0).as_slice(),
        [ReplyPart::Markdown(_)]
    ));
}

#[test]
fn renders_nested_formulas_and_preserves_indented_code_and_references() {
    use math_containers::Container;

    let source = r"4. First $x^2$.
   Fits with \(y_1\).
   - Nested $z_2$.

   $$w^3$$

5. Read the [paper][source].

       $literal$

> **Quoted** $a_1$.
> With $b_2$.
>
> $$
> \frac{1}{2}
> $$

[source]: https://example.org/paper";
    let parts = reply_parts(source, 0x27272a);
    let [
        ReplyPart::Container(list),
        ReplyPart::Container(quote_container),
        ..,
    ] = parts.as_slice()
    else {
        panic!("expected the ordered list and quote")
    };
    let Container::List {
        start: Some(4),
        items,
        ..
    } = &**list
    else {
        panic!("expected the ordered list")
    };
    let Container::Quote(quote) = &**quote_container else {
        panic!("expected the quote")
    };
    let [first, second] = items.as_slice() else {
        panic!("expected two numbered items")
    };
    let [
        ReplyPart::Inline(line),
        ReplyPart::Container(nested),
        ReplyPart::Formula { source, .. },
        ..,
    ] = first.parts.as_slice()
    else {
        panic!("expected the inline paragraph, nested list, and display equation")
    };
    let Container::List { items, .. } = &**nested else {
        panic!("expected the nested list")
    };
    assert_eq!(line.formulas().collect::<Vec<_>>(), ["x^2", "y_1"]);
    assert_eq!(source.as_ref(), "w^3");
    assert!(
        matches!(items[0].parts.first(), Some(ReplyPart::Inline(line)) if line.formulas().eq(["z_2"]))
    );
    assert!(
        matches!(second.parts.as_slice(), [ReplyPart::Markdown(markup)] if markup.contains("    $literal$") && markup.contains("[source]: https://example.org/paper"))
    );
    assert!(
        matches!(quote.as_slice(), [ReplyPart::Inline(line), ReplyPart::Formula { source, .. }, ..] if line.formulas().eq(["a_1", "b_2"]) && source.as_ref() == r"\frac{1}{2}")
    );
}

#[test]
fn deeply_nested_containers_fall_back_to_markdown_at_the_depth_cap() {
    // Container parsing recurses once per nesting level; the depth cap
    // stops it so hostile nesting cannot overflow the stack. Past the cap
    // the rest of the block is plain Markdown, which keeps the formula
    // text visible instead of rendering it.
    for marker in ["> ", "+ "] {
        for levels in [64, 512] {
            let source = format!("{}$x$", marker.repeat(levels));
            let parts = reply_parts(&source, 0x27272a);
            let [ReplyPart::Markdown(markup)] = parts.as_slice() else {
                panic!("expected one Markdown fallback part for {levels} levels of {marker:?}");
            };
            assert!(
                markup.contains("$x$"),
                "{levels} levels of {marker:?} must keep the source text"
            );
        }
    }
}

#[test]
fn parses_containers_below_the_depth_cap() {
    // The cap must not change ordinary nesting: three quote levels still
    // parse into three containers with the formula rendered innermost.
    let parts = reply_parts("> > > $x$", 0x27272a);
    let [ReplyPart::Container(container)] = parts.as_slice() else {
        panic!("expected a quote container");
    };
    let mut container = Arc::clone(container);
    for level in 1..=3 {
        let math_containers::Container::Quote(parts) = container.as_ref() else {
            panic!("expected quote container at level {level}");
        };
        match (level, parts.as_slice()) {
            (1..=2, [ReplyPart::Container(next)]) => container = Arc::clone(next),
            (3, [ReplyPart::Inline(line)]) => {
                assert_eq!(line.formulas().collect::<Vec<_>>(), ["x"]);
            }
            _ => panic!("unexpected parts at level {level}"),
        }
    }
}

#[test]
fn preserves_safe_markdown_including_links_and_literal_code() {
    let source = "# Reply\n\n1. **Bold** and *italic*\n2. [Guide][guide]\n\n\
                      | Column | Value |\n| ------ | ----- |\n| Code | `<img>` |\n\n\
                      ```text\n[example](file:///tmp/demo)\n```\n\n\
                      <https://example.org/paper>\n\n[guide]: https://example.org/docs";
    assert_eq!(safe_markdown(source), Some(Cow::Borrowed(source)));
}

#[test]
fn removes_images_and_unsafe_targets_without_erasing_link_labels() {
    let source = "Résumé [**saved file**](file:///notes.tex) and [paper][paper].\n\n\
                      <img src=\"file:///local.png\">\n\n\
                      ![remote](https://example.org/remote.png) ![reference][image]\n\n\
                      [email][mail] [account](https://name:pass@localhost)\n\n\
                      [paper]: https://example.org/paper\n\
                      [image]: https://example.org/image.png\n\
                      [mail]: mailto:someone@localhost";
    let safe = safe_markdown(source).expect("safe Markdown").into_owned();
    assert!(safe.contains("Résumé **saved file** and [paper][paper]."));
    assert!(safe.contains("email account"));
    assert!(!safe.contains("<img"));
    assert!(!safe.contains("!["));
    assert!(!safe.contains("file:"));
    assert!(!safe.contains("mailto:"));
    assert!(!safe.contains("name:pass"));
}

#[test]
fn refuses_new_images_formed_by_rejoining_text() {
    let source = "![label]<!-- comment -->(https://example.org/image.png)";
    assert!(safe_markdown(source).is_none());
    let literal = format!("{source}\n```\n<img src=\"file:///notes.tex\">");
    let markup = literal_markdown(&literal);
    let root = ::markdown::to_mdast(&markup, &ParseOptions::gfm()).unwrap();
    assert!(matches!(
        root.children().unwrap().as_slice(),
        [Node::Code(code)] if code.value == literal
    ));
}

fn part_signatures(parts: &[ReplyPart]) -> Vec<String> {
    signatures(parts, true)
}

// Eviction can legitimately change image identity between independent parses.
fn part_shape_signatures(parts: &[ReplyPart]) -> Vec<String> {
    signatures(parts, false)
}

fn signatures(parts: &[ReplyPart], include_raster: bool) -> Vec<String> {
    parts
        .iter()
        .map(|part| match part {
            ReplyPart::Markdown(markup) => format!("markdown:{markup}"),
            ReplyPart::Inline(paragraph) => format!(
                "inline:{}",
                paragraph.formulas().collect::<Vec<_>>().join(",")
            ),
            ReplyPart::Container(container) => {
                let nested = match &**container {
                    math_containers::Container::Quote(parts) => signatures(parts, include_raster),
                    math_containers::Container::List { items, .. } => items
                        .iter()
                        .flat_map(|item| signatures(&item.parts, include_raster))
                        .collect(),
                };
                format!("container:{}", nested.join("|"))
            }
            ReplyPart::Formula { source, image } => format!(
                "formula:{source}:{}{}x{}",
                if include_raster {
                    format!("{:p}:", image.image)
                } else {
                    String::new()
                },
                f32::from(image.width),
                f32::from(image.height)
            ),
        })
        .collect()
}

/// Serializes tests whose assertions observe the process-wide math
/// cache (raster identity, exclusive-drop drains) against each other;
/// other tests filling the cache concurrently could evict or drain
/// the very entries these assertions are about.
static CACHE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_cache_tests() -> std::sync::MutexGuard<'static, ()> {
    CACHE_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[test]
fn cached_rendering_produces_identical_parts_and_reuses_rasters() {
    let _cache_guard = lock_cache_tests();
    let source = "Before $x_cached_identical^2$.\n\n$$\\frac{3}{2}$$\n\nAfter.";
    let first = reply_parts(source, 0x27272a);
    let second = reply_parts(source, 0x27272a);
    assert_eq!(part_signatures(&first), part_signatures(&second));
    // The display formula's raster is literally the same uploaded image.
    let raster = |parts: &[ReplyPart]| {
        parts.iter().find_map(|part| match part {
            ReplyPart::Formula { image, .. } => Some(image.image.clone()),
            _ => None,
        })
    };
    assert!(Arc::ptr_eq(
        &raster(&first).expect("display formula"),
        &raster(&second).expect("display formula")
    ));
}

#[test]
fn eviction_does_not_drop_a_formula_still_visible_in_reply_state() {
    let _cache_guard = lock_cache_tests();
    let state = ReplyState::new("$$x_visible_eviction^2$$".into(), 0x27272a);
    let visible_ptr = state
        .parts
        .iter()
        .find_map(|part| match part {
            ReplyPart::Formula { image, .. } => Some(Arc::as_ptr(&image.image) as usize),
            _ => None,
        })
        .expect("visible formula");
    // Push the visible formula out of the shared cache.
    for index in 0..(math_image::MAX_CACHED_MATH_IMAGES + 16) {
        math_image::render_cached(&format!("x_eviction_fill_{index}"), true, 13.0, 0x27272a)
            .expect("fill render");
    }
    let drops = math_image::take_exclusive_pending_image_drops();
    assert!(
        drops
            .iter()
            .all(|image| Arc::as_ptr(image) as usize != visible_ptr),
        "a still-visible formula's texture must survive cache eviction"
    );

    // Once the visible parts are dropped the evicted texture becomes
    // exclusively owned by the pending queue and is droppable.
    drop(state);
    let drops = math_image::take_exclusive_pending_image_drops();
    assert!(
        drops
            .iter()
            .any(|image| Arc::as_ptr(image) as usize == visible_ptr),
        "unreferenced evicted texture should be reported for dropping"
    );
}

#[test]
fn streaming_append_is_throttled_and_then_matches_a_full_parse() {
    let _cache_guard = lock_cache_tests();
    let first_source = "First $x_throttled^2$.";
    let extended = format!("{first_source}\n\nSecond paragraph.");
    let mut state = ReplyState::new(first_source.into(), 0x27272a);
    let parsed_parts = state.parts.clone();
    let last_parse = state.last_parse.expect("initial parse landed");

    // A chunk arriving inside the interval keeps the parsed parts and
    // holds the new text as pending instead of re-parsing everything.
    let action = state.plan_refresh(
        extended.clone().into(),
        0x27272a,
        last_parse + Duration::from_millis(10),
    );
    assert_eq!(action, RefreshAction::After(Duration::from_millis(50)));
    assert!(Arc::ptr_eq(&state.parts, &parsed_parts));
    assert_eq!(&*state.desired_source, extended.as_str());

    // Once the interval elapses the pending text is due for a parse.
    let action = state.plan_refresh(
        extended.clone().into(),
        0x27272a,
        last_parse + REPARSE_INTERVAL + Duration::from_millis(1),
    );
    assert_eq!(action, RefreshAction::Start);

    // The background worker's result (simulated here) installs only
    // for the current generation and produces exactly the parts a
    // fresh full parse of the extended text yields.
    let generation = state.generation;
    state.parse_generation = generation;
    let parsed = parse_reply(&extended, 0x27272a, first_source, &state.committed.clone());
    let installed = state.install_parse(
        generation,
        extended.clone().into(),
        0x27272a,
        parsed,
        last_parse + REPARSE_INTERVAL + Duration::from_millis(2),
    );
    assert!(installed);
    assert_eq!(state.source, state.desired_source);
    let expected = reply_parts(&extended, 0x27272a);
    assert_eq!(part_signatures(&state.parts), part_signatures(&expected));

    // A colour change is never throttled and invalidates the
    // committed prefix (its rasters are in the old colour).
    let action = state.plan_refresh(
        extended.into(),
        0xffffff,
        state.last_parse.expect("parse landed") + Duration::from_millis(1),
    );
    assert_eq!(action, RefreshAction::Start);
    assert_eq!(state.desired_color, 0xffffff);
    assert_eq!(state.committed.prefix_len, 0);
    assert!(state.committed.parts.is_empty());
}

#[test]
fn superseded_parse_publishes_intermediate_prefix_then_newest_installs() {
    let first_source = "First $x_superseded^2$.";
    let extended = format!("{first_source}\n\nSecond paragraph.");
    let further = format!("{extended}\n\nThird $y_superseded^2$.");
    let mut state = ReplyState::new(first_source.into(), 0x27272a);
    let last_parse = state.last_parse.expect("initial parse landed");

    // A parse starts for `extended`, but newer text arrives before it
    // lands: its generation is superseded.
    assert_eq!(
        state.plan_refresh(
            extended.clone().into(),
            0x27272a,
            last_parse + REPARSE_INTERVAL + Duration::from_millis(1),
        ),
        RefreshAction::Start
    );
    let stale_generation = state.generation;
    let stale = parse_reply(&extended, 0x27272a, first_source, &state.committed.clone());
    assert_eq!(
        state.plan_refresh(
            further.clone().into(),
            0x27272a,
            last_parse + REPARSE_INTERVAL + Duration::from_millis(2),
        ),
        RefreshAction::Start
    );

    // The stale snapshot strictly advances the displayed text, is a
    // prefix of the desired text, and is in the desired colour, so it
    // publishes as an intermediate result instead of freezing the
    // reply until the stream pauses.
    state.parse_generation = stale_generation;
    assert!(state.install_parse(
        stale_generation,
        extended.clone().into(),
        0x27272a,
        stale,
        last_parse,
    ));
    assert_eq!(&*state.source, extended.as_str());
    assert_eq!(
        part_shape_signatures(&state.parts),
        part_shape_signatures(&reply_parts(&extended, 0x27272a))
    );
    assert_eq!(&*state.desired_source, further.as_str());

    // The newest generation then installs normally, building on the
    // intermediate publish's committed prefix.
    let generation = state.generation;
    state.parse_generation = generation;
    let parsed = parse_reply(&further, 0x27272a, &extended, &state.committed.clone());
    assert!(state.install_parse(
        generation,
        further.clone().into(),
        0x27272a,
        parsed,
        last_parse,
    ));
    let expected = reply_parts(&further, 0x27272a);
    assert_eq!(
        part_shape_signatures(&state.parts),
        part_shape_signatures(&expected)
    );

    // A snapshot that is neither current nor advancing the displayed
    // text (here: desired text was replaced by unrelated content) is
    // still discarded without being displayed.
    let installed_parts = state.parts.clone();
    assert_eq!(
        state.plan_refresh(
            "Different $z_superseded^2$.".into(),
            0x27272a,
            last_parse + REPARSE_INTERVAL + Duration::from_millis(3),
        ),
        RefreshAction::Start
    );
    state.parse_generation = generation;
    let stale_further = parse_reply(
        &further,
        0x27272a,
        first_source,
        &CommittedReply::empty(0x27272a),
    );
    assert!(!state.install_parse(
        generation,
        further.into(),
        0x27272a,
        stale_further,
        last_parse,
    ));
    assert!(Arc::ptr_eq(&state.parts, &installed_parts));
}

#[test]
fn incremental_streaming_parse_matches_full_parse_at_every_step() {
    // Each step appends a block: an inline-formula paragraph, a
    // fenced code block holding a literal formula and blank lines, a
    // display formula whose body contains a blank line, and a final
    // active paragraph.
    let steps = [
        "First $a_incremental^2$.",
        "First $a_incremental^2$.\n\n```tex\n$$literal$$\n\nstill code $not_math$\n```",
        "First $a_incremental^2$.\n\n```tex\n$$literal$$\n\nstill code $not_math$\n```\n\n$$\nb_incremental^2\n\nc_incremental^2\n$$",
        "First $a_incremental^2$.\n\n```tex\n$$literal$$\n\nstill code $not_math$\n```\n\n$$\nb_incremental^2\n\nc_incremental^2\n$$\n\nAfter $d_incremental^2$ and \\(e_incremental\\).",
    ];
    let mut base = "";
    let mut committed = CommittedReply::empty(0x27272a);
    for step in steps {
        let parsed = parse_reply(step, 0x27272a, base, &committed);
        let expected = reply_parts(step, 0x27272a);
        assert_eq!(
            part_shape_signatures(&parsed.parts),
            part_shape_signatures(&expected),
            "incremental parse diverged at step: {step:?}"
        );
        // Once a stable boundary exists the committed prefix is a
        // proper prefix of the source, carried into the next step.
        base = step;
        committed = parsed.committed;
    }
    assert!(committed.prefix_len > 0, "later steps must reuse a prefix");
    assert!(committed.prefix_len < steps[3].len());
    // Only the committed blocks' formulas ($a…$ and the display
    // formula) are charged; the trailing paragraph's two are not
    // committed yet and must not be double-charged next parse.
    assert_eq!(committed.formulas, 2);
}

#[test]
fn incremental_parse_keeps_a_loose_list_as_one_list() {
    // A blank line inside a loose list does not end it: committing
    // the first item before the second streams in would render two
    // lists where a full parse renders one.
    let steps = [
        "Intro $a_list^2$.\n\n- First $b_list$",
        "Intro $a_list^2$.\n\n- First $b_list$\n\n- Second $c_list$",
        "Intro $a_list^2$.\n\n- First $b_list$\n\n- Second $c_list$\n\nTail $d_list$.",
    ];
    let mut base = "";
    let mut committed = CommittedReply::empty(0x27272a);
    for step in steps {
        let parsed = parse_reply(step, 0x27272a, base, &committed);
        let expected = reply_parts(step, 0x27272a);
        assert_eq!(
            part_shape_signatures(&parsed.parts),
            part_shape_signatures(&expected),
            "loose-list step diverged: {step:?}"
        );
        base = step;
        committed = parsed.committed;
    }
}

#[test]
fn incremental_parse_does_not_commit_trailing_list_or_quote_at_eof() {
    // A chunk ending on a blank line right after a list item or a
    // blockquote paragraph must not commit that block: the next
    // chunk may continue the same loose list / multi-paragraph
    // blockquote, and committing would permanently split it.
    let intro = "Intro $a_eof^2$.";
    for steps in [
        [
            "Intro $a_eof^2$.\n\n- First $b_eof$\n\n",
            "Intro $a_eof^2$.\n\n- First $b_eof$\n\n- Second $c_eof$",
        ],
        [
            "Intro $a_eof^2$.\n\n> Quote $b_eof$.\n\n",
            "Intro $a_eof^2$.\n\n> Quote $b_eof$.\n\n> More $c_eof$.",
        ],
        // An indented continuation paragraph is still part of the
        // list item: the block must stay marked as a list across it
        // so the trailing blank line does not commit at EOF.
        [
            "Intro $a_eof^2$.\n\n- First $b_eof$\n\n  Continuation $c_eof$.\n\n",
            "Intro $a_eof^2$.\n\n- First $b_eof$\n\n  Continuation $c_eof$.\n\n- Second $d_eof$",
        ],
    ] {
        let mut base = "";
        let mut committed = CommittedReply::empty(0x27272a);
        for (index, step) in steps.iter().enumerate() {
            let parsed = parse_reply(step, 0x27272a, base, &committed);
            let expected = reply_parts(step, 0x27272a);
            assert_eq!(
                part_shape_signatures(&parsed.parts),
                part_shape_signatures(&expected),
                "eof-block step diverged: {step:?}"
            );
            if index == 0 {
                assert!(
                    parsed.committed.prefix_len <= intro.len(),
                    "trailing list/quote block must not be committed at eof: {:?}",
                    &step[..parsed.committed.prefix_len.min(step.len())]
                );
            }
            base = step;
            committed = parsed.committed;
        }
    }
}

#[test]
fn adopting_a_new_pending_parse_counter_transfers_the_in_flight_count() {
    let mut state = ReplyState::new("First $x_counter^2$.".into(), 0x27272a);
    let old = Rc::new(Cell::new(1));
    state.pending_parses = old.clone();
    state.parse_generation = 7;

    // A reused entity (same scope/index, fresh counter from
    // `show_history`) adopts the new counter and transfers its
    // in-flight parse, so the pane's anchor keeps waiting.
    let new = Rc::new(Cell::new(0));
    state.adopt_pending_parses(new.clone());
    assert!(Rc::ptr_eq(&state.pending_parses, &new));
    assert_eq!(old.get(), 0);
    assert_eq!(new.get(), 1);

    // With nothing in flight only the pointer moves.
    state.parse_generation = 0;
    let newer = Rc::new(Cell::new(0));
    state.adopt_pending_parses(newer.clone());
    assert!(Rc::ptr_eq(&state.pending_parses, &newer));
    assert_eq!(
        new.get(),
        1,
        "finished parse stays counted on its old counter"
    );
    assert_eq!(newer.get(), 0);

    // Adopting the already-current counter is a no-op.
    state.parse_generation = 3;
    state.adopt_pending_parses(newer.clone());
    assert_eq!(newer.get(), 0);
}

#[test]
fn dropping_reply_state_with_a_parse_in_flight_releases_its_count() {
    // Unmounting mid-parse cancels the task before `install_parse`
    // can decrement; `Drop` must release the count itself or the
    // pane's scroll anchor would wait forever.
    let counter = Rc::new(Cell::new(1));
    let mut state = ReplyState::new("First $x_drop^2$.".into(), 0x27272a);
    state.pending_parses = counter.clone();
    state.parse_generation = 7;
    drop(state);
    assert_eq!(counter.get(), 0);

    // No parse in flight: drop leaves other states' counts alone.
    let mut state = ReplyState::new("First $x_drop^2$.".into(), 0x27272a);
    state.pending_parses = counter.clone();
    counter.set(2);
    drop(state);
    assert_eq!(counter.get(), 2);
}

#[test]
fn nested_definition_in_suffix_falls_back_to_a_full_parse() {
    // Definitions nested in containers are invisible to a line scan;
    // the AST guard must still catch them so a later definition
    // cannot change how committed reference-style links render.
    assert!(contains_definition("> [pic]: https://example.org/pic.png"));
    assert!(contains_definition("- [pic]: https://example.org/pic.png"));
    assert!(!contains_definition("Just [pic] and $x_nested_def^2$."));

    let first = "See [pic] and $x_nested_def^2$.\n\nMore text here.";
    let first_parsed = parse_reply(first, 0x27272a, "", &CommittedReply::empty(0x27272a));
    assert!(first_parsed.committed.prefix_len > 0);
    let extended = format!("{first}\n\n> [pic]: https://example.org/pic.png");
    let parsed = parse_reply(&extended, 0x27272a, first, &first_parsed.committed);
    let expected = reply_parts(&extended, 0x27272a);
    assert_eq!(
        part_shape_signatures(&parsed.parts),
        part_shape_signatures(&expected),
        "a nested definition must not change incremental output"
    );
    // The fallback commits nothing built incrementally.
    assert_eq!(parsed.committed.prefix_len, 0);
}

#[test]
fn incremental_parse_preserves_the_full_parsers_budget_order() {
    // A full parse charges a display formula before the inline
    // formulas in the segment preceding it. With the inline budget
    // already spent on committed blocks, the incremental parse must
    // fall back to a full parse instead of starving the display.
    let inlines = (0..MAX_FORMULAS_PER_REPLY)
        .map(|index| format!("$x_order_{index}$"))
        .collect::<Vec<_>>()
        .join(" ");
    let first = format!("{inlines}.\n\nTail start.");
    let first_parsed = parse_reply(&first, 0x27272a, "", &CommittedReply::empty(0x27272a));
    assert_eq!(first_parsed.committed.formulas, MAX_FORMULAS_PER_REPLY);

    let extended = format!("{first}\n\n$$x_order_display$$");
    let parsed = parse_reply(&extended, 0x27272a, &first, &first_parsed.committed);
    let expected = reply_parts(&extended, 0x27272a);
    assert_eq!(
        part_shape_signatures(&parsed.parts),
        part_shape_signatures(&expected),
        "budget order changed which formulas render"
    );
    // The display formula renders, and one committed inline (the
    // last that fits after it) stays literal instead.
    assert!(
        parsed
            .parts
            .iter()
            .any(|part| matches!(part, ReplyPart::Formula { .. })),
        "display formula must win a budget slot in full-parse order"
    );
    let inline_count = parsed.parts.iter().fold(0, |count, part| match part {
        ReplyPart::Inline(paragraph) => count + paragraph.formulas().count(),
        _ => count,
    });
    assert_eq!(inline_count, MAX_FORMULAS_PER_REPLY - 1);
}

#[test]
fn incremental_parse_preserves_formula_budgets_across_committed_blocks() {
    // 40 display formulas: a full parse renders only the first
    // MAX_FORMULAS_PER_REPLY. Splitting the append across two steps
    // must land on the same count, charged across the committed
    // prefix and the trailing re-parse alike.
    let mut source = String::new();
    for index in 0..40 {
        source.push_str(&format!("$$x_budget_{index}$$\n\n"));
    }
    let halfway = source
        .match_indices("\n\n")
        .nth(20)
        .map(|(index, _)| index + 2)
        .expect("halfway boundary");
    let first = &source[..halfway];
    let first_parsed = parse_reply(first, 0x27272a, "", &CommittedReply::empty(0x27272a));
    assert_eq!(first_parsed.committed.formulas, 21);

    let parsed = parse_reply(&source, 0x27272a, first, &first_parsed.committed);
    let expected = reply_parts(&source, 0x27272a);
    assert_eq!(
        part_shape_signatures(&parsed.parts),
        part_shape_signatures(&expected),
        "budget carry-over changed the rendered formulas"
    );
    assert_eq!(parsed.committed.formulas, MAX_FORMULAS_PER_REPLY);
    assert_eq!(
        parsed
            .parts
            .iter()
            .filter(|part| matches!(part, ReplyPart::Formula { .. }))
            .count(),
        MAX_FORMULAS_PER_REPLY
    );
}

#[test]
fn colour_change_reparses_and_releases_superseded_textures() {
    let _cache_guard = lock_cache_tests();
    let source = "$$x_colour_change^2$$";
    let mut state = ReplyState::new(source.into(), 0x27272a);
    let old_ptr = state
        .parts
        .iter()
        .find_map(|part| match part {
            ReplyPart::Formula { image, .. } => Some(Arc::as_ptr(&image.image) as usize),
            _ => None,
        })
        .expect("old-colour formula");

    // The colour change starts immediately (never throttled) and
    // drops the committed prefix rendered in the old colour.
    let action = state.plan_refresh(
        source.into(),
        0xffffff,
        state.last_parse.expect("parsed") + Duration::from_millis(1),
    );
    assert_eq!(action, RefreshAction::Start);
    assert!(state.committed.parts.is_empty());

    let generation = state.generation;
    state.parse_generation = generation;
    let parsed = parse_reply(source, 0xffffff, source, &state.committed.clone());
    assert!(state.install_parse(
        generation,
        source.into(),
        0xffffff,
        parsed,
        state.last_parse.expect("parsed"),
    ));
    assert_eq!(state.color, 0xffffff);
    let new_ptr = state
        .parts
        .iter()
        .find_map(|part| match part {
            ReplyPart::Formula { image, .. } => Some(Arc::as_ptr(&image.image) as usize),
            _ => None,
        })
        .expect("new-colour formula");
    assert_ne!(old_ptr, new_ptr, "colour change must re-rasterize");

    // Evicting the superseded old-colour raster from the shared cache
    // queues it for dropping now that no displayed part references it,
    // while the visible new-colour raster must survive the same drain.
    for index in 0..(math_image::MAX_CACHED_MATH_IMAGES + 16) {
        math_image::render_cached(&format!("x_colour_fill_{index}"), true, 13.0, 0x27272a)
            .expect("fill render");
    }
    let drops = math_image::take_exclusive_pending_image_drops();
    assert!(
        drops
            .iter()
            .any(|image| Arc::as_ptr(image) as usize == old_ptr),
        "superseded old-colour texture should be droppable"
    );
    assert!(
        drops
            .iter()
            .all(|image| Arc::as_ptr(image) as usize != new_ptr),
        "visible new-colour texture must not be dropped"
    );
}

#[test]
fn formula_count_and_area_limits_apply_to_cached_and_fresh_renders() {
    let mut many = String::new();
    for index in 0..40 {
        many.push_str(&format!("$$x_count_limit_{index}$$\n\n"));
    }
    let parts = reply_parts(&many, 0x27272a);
    assert_eq!(
        parts
            .iter()
            .filter(|part| matches!(part, ReplyPart::Formula { .. }))
            .count(),
        MAX_FORMULAS_PER_REPLY
    );

    // Too little remaining area: the formula stays literal Markdown.
    let mut math = ReplyMath::new(0x27272a);
    math.remaining_area = 1.0;
    let parts = reply_parts_with_math("$$x_area_limit^2$$", 0, &mut math);
    assert!(
        parts
            .iter()
            .all(|part| matches!(part, ReplyPart::Markdown(_))),
        "area-starved reply must not render the formula: {parts:?}",
        parts = parts.len()
    );

    // The same formula renders for a reply whose budget allows it; the
    // area check is per reply, not a cache poison.
    let parts = reply_parts("$$x_area_limit^2$$", 0x27272a);
    assert!(matches!(parts.first(), Some(ReplyPart::Formula { .. })));

    // No formulas at all once the count budget is spent.
    let mut math = ReplyMath::new(0x27272a);
    math.remaining_formulas = 0;
    let parts = reply_parts_with_math("$$x_area_limit^2$$", 0, &mut math);
    assert!(matches!(parts.as_slice(), [ReplyPart::Markdown(_)]));
}

#[cfg(feature = "ui-tests")]
#[gpui::test]
fn streaming_timer_reparses_the_pending_reply_at_interval_expiry(cx: &mut gpui::TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    use gpui::{Context, Render};

    struct StreamingReplyView {
        source: SharedString,
        palette: Palette,
    }

    impl Render for StreamingReplyView {
        fn render(&mut self, _: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().child(assistant_reply(
                0,
                "".into(),
                std::rc::Rc::new(std::cell::Cell::new(0)),
                self.source.clone(),
                self.palette,
            ))
        }
    }

    cx.update(crate::initialize_app);
    let (view, cx) = cx.add_window_view(|_, cx| StreamingReplyView {
        source: "First $x_timer^2$.".into(),
        palette: Palette::for_theme(cx),
    });
    // The parse runs on the background executor; once it lands, the
    // formula appears. (The test harness draws until parked on
    // window creation, so the empty first frame itself is not
    // observable here — the plan/install tests above pin that the
    // scheduling render never parses.)
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("assistant-math-line").is_some());

    // A streaming append inside the interval is held back: the display
    // formula from the new chunk is not parsed yet.
    cx.update(|_, app| {
        view.update(app, |view, cx| {
            view.source = "First $x_timer^2$.\n\n$$y_timer^2$$".into();
            cx.notify();
        });
    });
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("assistant-formula-1").is_none());

    // The single re-parse timer fires at expiry and re-renders the
    // pending reply without any further source change.
    cx.background_executor
        .advance_clock(REPARSE_INTERVAL + Duration::from_millis(1));
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("assistant-formula-1").is_some());
}

#[cfg(feature = "ui-tests")]
#[gpui::test]
fn background_parse_keeps_previous_parts_visible_and_rerenders_on_colour_change(
    cx: &mut gpui::TestAppContext,
) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    use gpui::{Context, Render};

    struct ColourReplyView {
        source: SharedString,
        palette: Palette,
    }

    impl Render for ColourReplyView {
        fn render(&mut self, _: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().child(assistant_reply(
                0,
                "".into(),
                std::rc::Rc::new(std::cell::Cell::new(0)),
                self.source.clone(),
                self.palette,
            ))
        }
    }

    cx.update(crate::initialize_app);
    let (view, cx) = cx.add_window_view(|_, cx| ColourReplyView {
        source: "First $x_background^2$.".into(),
        palette: Palette::for_theme(cx),
    });
    // (a) The background parse lands and updates the UI. (The test
    // harness draws until parked on window creation, so it cannot
    // observe the pre-parse frame; the pure plan/install tests pin
    // that scheduling never parses or replaces the displayed parts.)
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("assistant-math-line").is_some());

    // A colour change keeps the previous parts on screen while the
    // new-colour parse runs in the background, then swaps them in.
    cx.update(|_, app| {
        view.update(app, |view, cx| {
            view.palette.text = 0x123456;
            cx.notify();
        });
    });
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("assistant-math-line").is_some());
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(
        cx.debug_bounds("assistant-math-line").is_some(),
        "re-coloured parse must land without blanking the reply"
    );
}

#[test]
fn validates_only_absolute_web_urls_without_credentials() {
    assert!(safe_link("HTTP://example.org"));
    assert!(safe_link("https://[::1]:8443/?q=a@b"));
    assert!(safe_link("https://例え.jp/資料"));
    for target in [
        "https://user@localhost",
        "https://@example.org",
        "https:///example.org",
        "https://example.org\\resource",
        "https://example.org\n/file",
        "//example.org",
        "relative/path",
        "mailto:test@localhost",
        "file:///etc/passwd",
        "javascript:alert(1)",
    ] {
        assert!(!safe_link(target), "{target}");
    }
}
