//! The `nitro!` macro: **a fluent wiring function in, both engines out**.
//!
//! The macro body is a single, *valid Rust* function written against the
//! fluent API: it takes the builder as a parameter, wires streams with
//! ordinary `let` chains, and returns its output stream(s). The macro parses
//! the function, derives the DAG from the method chains, and expands to a
//! module (named after the function) containing:
//!
//! - `wire(g)` — your function, **verbatim** (renamed `wire`), reusable as
//!   ordinary fluent wiring;
//! - `interpreted()` — the graph built through `wire`, returning a `Runner`
//!   plus a typed handle per output;
//! - `compiled(run_mode, run_for)` — a fully monomorphized runner derived
//!   from the same tokens: node state in locals, tick propagation as
//!   `bool`s, every `Op::cycle` call (closures included) visible to the
//!   compiler;
//! - `nested(g, inputs...)` — the whole graph mounted as a **single
//!   compiled node** (an "island") inside an interpreted graph under
//!   construction. One closure owns all inner state; the outer engine pays
//!   one dyn call per activation for the entire sub-graph. Inner schedules
//!   (tickers, delays) are demultiplexed through a private queue, with only
//!   the earliest forwarded to the outer kernel;
//! - `run(tier, run_mode, run_for)` — either standalone engine, same outputs.
//!   See "Choosing a tier" below.
//!
//! ```ignore
//! wingfoil::nitro! {
//!     pub fn evens_sum(g: &GraphBuilder) -> Stream<u64> {
//!         let count = g.ticker(PERIOD).count();
//!         let is_even = count.map(|i| i.is_multiple_of(2));
//!         count.filter(&is_even).fold(0u64, |acc, v| *acc += v)
//!     }
//! }
//!
//! let (mut runner, sum) = evens_sum::interpreted();
//! let (sum2,) = evens_sum::compiled(run_mode, run_for);
//! let (sum3,) = evens_sum::run(Tier::default(), run_mode, run_for)?;
//! ```
//!
//! # Choosing a tier — and debugging whichever you chose
//!
//! `interpreted()` and `compiled()` are deliberately shaped differently — a
//! runner plus handles you read *after* running, versus run bounds in and
//! values out — which is exactly what would stop a caller swapping engines
//! behind a flag. `run(tier, run_mode, run_for)` reconciles them: one
//! signature, one output tuple, the engine as an argument. It is emitted
//! alongside `compiled()`, i.e. for a self-contained graph.
//!
//! `Tier::default()` resolves from the `WINGFOIL_TIER` environment variable,
//! falling back to the build profile (interpreted in debug, compiled in
//! release). Both engines are in the binary either way, so that variable
//! flips tiers **without a rebuild** — a release binary misbehaving in the
//! field can be re-run once under `WINGFOIL_TIER=interpreted` for the
//! interpreted engine's extra diagnostics out of the same executable.
//!
//! What the interpreted tier still has that the monomorphized ones do not:
//! the `instrument-*` tracing spans, and dynamic graph surgery. What it no
//! longer has to itself is **per-node error context**. Every tier names the
//! node and the lifecycle hook a failure came from, and the monomorphized
//! tiers name it *better*, because this macro knows the binding the user
//! wrote where the interpreted engine has only the op's `type_name`:
//!
//! ```text
//! interpreted   node 5 (Map) cycle: <the op's error>
//! compiled      node 5 (odd_str: map) cycle: <the op's error>
//! nested        island node 5 (odd_str: map) cycle: <the op's error>
//! ```
//!
//! Intermediate (unnamed) nodes fall back to their `wf_anon_N` slot name —
//! the same name the generated code uses. The labels are `&'static str`s
//! baked in at expansion time and attached with `anyhow::Context`, so they
//! are untouched unless a hook actually returns `Err`.
//!
//! # `compiled()` vs `nested()` — the graph *is* the program vs a *component*
//!
//! Both are generated from the same tokens and call the same `Op::cycle`
//! code, so they are semantically identical. They differ only in **who owns
//! the run loop**:
//!
//! - **`compiled()` — the whole program.** A standalone function that owns
//!   its own `Kernel`, keeps every node's state
//!   in local variables, runs the entire cycle loop to completion, and
//!   returns the declared output values. It is the top-level driver; nothing
//!   else runs it. Because LLVM sees the whole graph as one function it fuses
//!   across node boundaries and constant-folds (the dense speed-up). The
//!   price of being the whole program is that it is a closed box: static
//!   topology, outputs-only (no runner, no observing internals), and no IO,
//!   feedback, or live inputs.
//!
//! - **`nested()` — a component.** The same graph packed into a **single
//!   node** mounted inside a larger interpreted graph. It does *not* own a
//!   run loop — the outer interpreted engine drives it once per activation,
//!   like any node — but inside that node the dispatch is the *same*
//!   monomorphized straight-line code `compiled()` emits, so the interior
//!   runs at compiled speed. Inner tickers/delays can't touch the outer
//!   kernel directly, so the island keeps a private
//!   `TimeQueue` and forwards only its earliest
//!   pending time outward; on activation it pops the inner callbacks now due
//!   into its own dirty flags (a mini `begin_cycle`) and runs the interior.
//!   Time stays globally consistent because the island reads the outer
//!   engine's clock rather than keeping its own. The cost is one dyn call per
//!   activation at the boundary; the gain is composability — the island is
//!   one node, so the graph *around* it can be dynamic, IO-driven, observed,
//!   or itself contain other islands.
//!
//! This is the "islands of static in a sea of dynamic" pattern: reach for
//! `compiled()` when the whole computation is static and self-driving (a
//! backtest kernel, a build-time pipeline — run it, read the outputs); reach
//! for `nested()` when a mostly-dynamic or IO-driven graph has a hot inner
//! sub-computation worth compiling.
//!
//! Which expansions you get is a syntactic tell: a **self-contained** graph
//! (sources inside, no stream parameters) emits `compiled()` **and**
//! `nested()` — it can run as a whole program *or* mount as a source-island.
//! An **input-taking** graph (`fn ema(g, price: &Stream<f64>) -> Stream<f64>`)
//! emits **only** `nested()` — it inherently needs its inputs fed, so it is a
//! component, never a standalone program.
//!
//! The function takes the builder (any name) as its first parameter, then
//! optionally input streams (`name: &Stream<T>`) — the graph's edges in,
//! usable as chain roots. It returns `Stream<T>` — or a tuple
//! `(Stream<A>, Stream<B>, ...)` with a matching tuple of bound names as
//! the tail expression. A graph with inputs cannot run standalone, so it
//! expands to `wire` + `nested` only, and must have exactly one output
//! (a composite is one node with one output); `nested` is likewise only
//! emitted for single-output graphs. A passively read input (sample's data
//! edge) does not activate the island.
//!
//! **The op set is open.** The macro has no per-op table: every method call —
//! built-in catalog op or user-defined — is dispatched through one mechanism,
//! the naming-convention forwarder functions (`__wf_op_<name>_cycle` /
//! `_cycle_owned` / `_start` / `_start_owned` / `_seed_state` / `_seed_value`,
//! plus the `__WF_OP_<NAME>_ACTIVATION` / `_PASSIVE` consts) that `#[op]`
//! generates next to the op's impl. The macro never names an op type: rustc's
//! inference resolves it from the argument types, and the consts fold into
//! the dispatch conditions after monomorphization. Call arguments classify
//! at expansion time: `&name` naming a bound stream → an input edge (active,
//! read by value, in call order after the receiver); a literal closure → the
//! op's by-value config; anything else → the plain config (one value or a
//! tuple). The macro knows exactly **two** method names of its own — the
//! topology combinators `.map_n(N, f)` / `.fan(N, |s| <sub-chain>)`, which
//! create N nodes (inexpressible per-node) and whose counts must be integer
//! literals so the unrolled DAG stays static — the static-topology answer
//! to "no wiring inside loops" below. Everything else, `.count()` and
//! `.ewma_per_tick(..)` included, is an ordinary op.
//!
//! **Composite faces.** A fluent method that wires several nodes — an op and
//! the projections splitting its output, like the execution layer's
//! `parents.algo(..)` — is written verbatim by binding its outputs to a tuple:
//! `let (desired, progress) = parents.algo(&landed, &reports, &clock);`. The
//! tuple is the tell (an op has one output): the macro asks the face's
//! `macro_rules!` shell for its definition and inlines the body as ordinary
//! nodes. See the `composite` module and `docs/decisions/composite-faces.md`;
//! a face that is one op under another name is `#[op(alias = ..)]` instead.
//! A **builder face** — `desired.wire_oms(..).trading_state(&t).build()` — is
//! written verbatim too: a chain ending in `.build()` whose first call is
//! `wire_<face>` is rewritten, from the face's `builder` definition, into the
//! defaults for the options it leaves out and the one face call its `build`
//! arm names.
//!
//! Arbitrary non-wiring statements are allowed anywhere in the body —
//! computing configs, declaring locals that closures capture, helper calls.
//! They are re-emitted into `compiled()` in source order (and are already
//! part of `wire()`), so both engines see them. Two rules, both enforced at
//! compile time: the builder and stream names may only appear in wiring
//! statements (`let name = <chain>;`) and the tail — wiring hidden inside
//! other code would build nodes `compiled()` cannot see; and passthrough
//! bindings may not shadow one another — `compiled()` inlines closures after
//! all statements run, so a shadowed capture would let the engines disagree.
//!
//! Limitations (v1): wiring itself must be straight-line (no wiring inside
//! loops/conditionals — the DAG must be static; use `.map_n` / `.fan` for
//! regular repeated topologies); and the **wake-driven** IO sources
//! `external` / `channel` (`Activation::THREADED`) are not expressible — a
//! compiled graph builds its `Kernel` without a ready receiver, so nothing can
//! set their dirty bit. Those live at the fluent layer, feeding compiled
//! islands through their inputs.
//!
//! Two things this list used to name are no longer limitations. The
//! `for_each` **sink** is an ordinary op (`ops::Sink`) and always emitted here
//! — the compiled expansion explicitly accounts for a side-effect-only node
//! whose value locals are write-only. And the busy-poll source `poll`
//! (`Activation::ALWAYS`) now works in both compiled tiers: the expansion
//! const-folds "does this graph spin" out of its ops' `ACTIVATION` consts and
//! calls `Kernel::set_spin`, and an island declares `always` outward so the
//! *outer* engine spins. Both are pinned by `tests/op_completeness.rs` and
//! `tests/poll_all_tiers.rs`.
//!
//! # When a method name doesn't resolve
//!
//! Because dispatch is by naming convention rather than a table, a method the
//! macro cannot dispatch surfaces as an *unresolved forwarder* rather than as a
//! message about the method. There are three cases, and they read differently:
//!
//! **A name reserved by `Stream`'s inherent interface** — `clone`, `handle`,
//! `graph`, `wire`, `value_slot`, `build` or `upstream` — is rejected with one
//! message explaining the collision. Those names cannot identify user ops:
//! ordinary fluent wiring would resolve the inherent method while compiled
//! emission resolved a same-named forwarder, making the two tiers mean
//! different things.
//!
//! ```text
//! error: `.build()` is reserved by `Stream`'s inherent interface and cannot be
//!        used as a `nitro!` op name: it consumes the whole graph into a
//!        `Runner` rather than adding a graph node — a `nitro!` block wires the
//!        graph, and the caller builds and runs it
//! ```
//!
//! This denylist is deliberately the small, closed inherent surface — it is not
//! an allowlist of valid ops. New built-in and user-defined op names still need
//! no macro-crate change; a new method on `impl<T> Stream<T>` does.
//!
//! **A method that cannot be an op** — `split` (two outputs, where an `Op` has
//! one `Out`), `feedback` (a cycle), or `collapse_accumulate` / `filter_none` /
//! `filter_map` (sugar over `fold` / `map_filter`) — is rejected with one
//! message naming what to write instead:
//!
//! ```text
//! error: `.split(..)` has no `nitro!` forwarder, so it cannot appear in a
//!        compiled graph: it is sugar over two `map`s — bind them separately:
//!        `let a = pairs.map(|t| t.0.clone()); let b = pairs.map(|t| t.1.clone());`
//! ```
//!
//! This list is short by design. Sugar that *can* become a real op is promoted
//! rather than listed — `not` and `collapse` were both rejected here until they
//! became [`ops::Not`] / [`ops::Collapse`] and started working outright.
//!
//! These are caught explicitly because they are a *closed* set and because they
//! otherwise give no usable signal at all: the method resolves fine on
//! `Stream`, so there is no "no method named" error — only two or three
//! `cannot find value __WF_OP_<NAME>_…` errors naming internal symbols.
//!
//! **A typo, or an op with no `#[op(build = …)]`,** still surfaces as those
//! forwarder errors, alongside rustc's `no method named …` for the fluent call:
//!
//! ```text
//! error[E0425]: cannot find value `__WF_OP_FROBNICATE_ACTIVATION` in this scope
//! error[E0599]: no method named `frobnicate` found for struct `Stream<T>`
//! ```
//!
//! **Read the `E0599`; the `__WF_OP_*` errors are its echo**, and rustc's
//! "a constant with a similar name exists" suggestions on them are noise (it is
//! offering to replace your method call with an internal constant — never the
//! fix). This cannot be reduced further: the op set is open, so the macro has
//! no way to know that `frobnicate` is not a user-defined op some other crate
//! provides. Closing it would mean reintroducing the per-op table that
//! `docs/decisions/macro-extensibility-decision.md` removed.

mod composite;

use std::collections::{HashMap, HashSet};

use proc_macro::TokenStream;
use proc_macro2::Span;
use proc_macro2::TokenStream as TokenStream2;
use proc_macro2::TokenTree;
use quote::{ToTokens, format_ident, quote};
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{
    Attribute, Expr, Ident, ImplItem, ItemFn, ItemImpl, LitStr, Pat, ReturnType, Stmt, Token, Type,
    Visibility, braced, parse_macro_input, parse_quote,
};

/// One node of the parsed DAG. There is **one emission mechanism**: every op
/// is dispatched through naming-convention forwarder functions
/// (`__wf_op_<method>_cycle` / `_cycle_owned` / `_start` / `_start_owned` /
/// `_seed_state` / `_seed_value`, plus the `__WF_OP_<METHOD>_ACTIVATION` and
/// `__WF_OP_<METHOD>_PASSIVE` consts), generated by `#[op]` next to the op's
/// impl — or hand-written for exotic shapes (fold's cfg-derived seeds,
/// sample's passive edge). The macro never names an op type: rustc's
/// inference resolves it from the argument types at the expansion site, and
/// per-op consts fold into the dispatch conditions after monomorphization.
///
/// Call-site classification (in `apply_call` / the source arm):
/// - an argument `&name` (or a bare input-parameter `name`) where `name` is
///   a stream bound in this graph → an **edge** (`refs`, receiver first);
/// - a literal closure → `closure`, passed by value at the cycle call (the
///   `cycle_owned_cfg` inference-deferral trick);
/// - anything else → `plain`, the op's `Cfg` (one value, or a tuple).
struct NodeDef {
    name: Ident,
    /// The op's method name, naming its forwarder family. `None` for input
    /// pseudo-nodes (stream parameters of the wiring fn), which have no
    /// storage or dispatch — the `nested` expansion reads their value/tick
    /// from the outer graph.
    method: Option<Ident>,
    /// Upstream node indices: the receiver first (combinators), then every
    /// `&stream` argument in call order. Empty for sources.
    refs: Vec<usize>,
    /// Non-stream, non-closure arguments, in call order — the op's `Cfg`.
    plain: Vec<Expr>,
    /// At most one literal-closure argument.
    closure: Option<Expr>,
    /// The op takes its edges as a **pair slice** (`&[(value, tick), ..]`)
    /// rather than a fixed-arity tuple, so it accepts a fan-in of any width
    /// from one signature. Set by the fan-in arms of `apply_call` (`fan` /
    /// `merge_all`, both of which emit the variadic `merge_n`) and by
    /// `push_combine` (`g.combine(&[..])`, which emits `CombineN`); every
    /// other node keeps the uniform tuple input. A variadic op is all-active
    /// by construction, so its dispatch condition skips the passive mask —
    /// which also keeps the mask's `>> position` shift inside `u32` when the
    /// fan-in is wider than 32.
    variadic: bool,
    /// The call-site turbofish, if any: `.stamp::<quote::produce>()`.
    ///
    /// Type arguments cannot ride the `Cfg` path the way values do — there is
    /// no value to forward — so they are carried here and re-emitted verbatim
    /// on the forwarder call. `#[op(explicit = ..)]` hoists the matching
    /// parameters to the front of the forwarder signature so this prefix binds
    /// them and lets rustc infer the rest.
    turbofish: Option<syn::AngleBracketedGenericArguments>,
}

impl NodeDef {
    fn is_input(&self) -> bool {
        self.method.is_none()
    }

    fn method(&self) -> &Ident {
        self.method
            .as_ref()
            .expect("invariant: input pseudo-nodes are skipped before emission")
    }

    /// The forwarder function ident `__wf_op_<method>_<kind>`, spanned at the
    /// call-site method so an op with no forwarders errors *there*.
    fn forwarder(&self, kind: &str) -> Ident {
        let method = self.method();
        Ident::new(&format!("__wf_op_{method}_{kind}"), method.span())
    }

    /// The leading `PhantomData::<..>` argument carrying a call-site turbofish
    /// into the forwarder, or nothing when the call had none.
    ///
    /// A type argument cannot ride the `Cfg` path the way a value does, and it
    /// cannot be a turbofish on the forwarder either: Rust wants all of a
    /// function's type arguments or none, and this macro never learns how many
    /// the forwarder has — it only ever sees a method-name token. So the stage
    /// crosses as a **value** whose type carries it, and inference resolves the
    /// op's parameter from the argument. `#[op(explicit = ..)]` is what makes
    /// the forwarder accept it.
    fn stage_arg(&self) -> TokenStream2 {
        match &self.turbofish {
            Some(tf) => {
                let args: Vec<&syn::GenericArgument> = tf.args.iter().collect();
                quote! { ::core::marker::PhantomData::<(#(#args,)*)>, }
            }
            None => quote! {},
        }
    }

    /// The `__WF_OP_<METHOD>_<kind>` const ident (ACTIVATION / PASSIVE).
    fn op_const(&self, kind: &str) -> Ident {
        let method = self.method();
        Ident::new(
            &format!("__WF_OP_{}_{kind}", method.to_string().to_uppercase()),
            method.span(),
        )
    }

    /// Whether this node keeps a `__cfg_<name>` local (any plain args).
    fn has_cfg(&self) -> bool {
        !self.plain.is_empty()
    }

    /// The plain-config expression: one value, or a tuple in call order.
    fn cfg_expr(&self) -> TokenStream2 {
        match self.plain.len() {
            0 => quote! { () },
            1 => {
                let e = &self.plain[0];
                quote! { #e }
            }
            _ => {
                let es = &self.plain;
                quote! { ( #(#es),* ) }
            }
        }
    }
}

struct NitroDef {
    /// The module name (= the wiring function's name).
    name: Ident,
    /// The wiring function, re-emitted verbatim as `wire` in the module.
    wire_fn: ItemFn,
    /// Whether the builder parameter is taken by reference.
    builder_by_ref: bool,
    /// Stream parameters after the builder — the graph's input edges — and
    /// their value types. Present only in the `wire` + `nested` expansions
    /// (a graph with inputs cannot run standalone).
    inputs: Vec<(Ident, Type)>,
    /// Output bindings (from the tail expression) and their value types
    /// (from the `Stream<T>` return type), in order.
    outs: Vec<(Ident, Type)>,
    nodes: Vec<NodeDef>,
    /// Non-wiring statements (config computation etc.), re-emitted into
    /// `compiled()` (and present verbatim in `wire()`). Each is paired with
    /// the number of nodes defined before it so `compiled()` can interleave
    /// them with node declarations in source order — a passthrough `let` that
    /// shadows an earlier one must not affect configs evaluated before it.
    passthrough: Vec<(usize, Stmt)>,
}

/// The root identifier of a method-call chain, if the expression is one.
fn chain_root(expr: &Expr) -> Option<&Ident> {
    let mut cur = expr;
    loop {
        match cur {
            Expr::MethodCall(mc) => cur = &mc.receiver,
            Expr::Path(p) => return p.path.get_ident(),
            _ => return None,
        }
    }
}

/// The first identifier in `tokens` that names the builder or a known stream,
/// if any — used to reject graph wiring hidden inside arbitrary (passthrough)
/// code, which `wire()` would execute but `compiled()` could not see. Returns
/// the offending [`Ident`] (with its span) so the error can name it precisely.
fn offending_graph_ident(
    tokens: TokenStream2,
    builder: &Ident,
    streams: &std::collections::HashMap<String, usize>,
) -> Option<Ident> {
    use proc_macro2::TokenTree;
    for tt in tokens {
        match tt {
            TokenTree::Ident(i) if i == *builder || streams.contains_key(&i.to_string()) => {
                return Some(i);
            }
            TokenTree::Group(gp) => {
                if let Some(found) = offending_graph_ident(gp.stream(), builder, streams) {
                    return Some(found);
                }
            }
            _ => {}
        }
    }
    None
}

/// Collect the identifiers a pattern binds (`let (a, b) = ..` → a, b).
fn pattern_idents(pat: &Pat, out: &mut Vec<Ident>) {
    match pat {
        Pat::Ident(p) => {
            out.push(p.ident.clone());
            if let Some((_, sub)) = &p.subpat {
                pattern_idents(sub, out);
            }
        }
        Pat::Type(p) => pattern_idents(&p.pat, out),
        Pat::Reference(p) => pattern_idents(&p.pat, out),
        Pat::Paren(p) => pattern_idents(&p.pat, out),
        Pat::Tuple(p) => p.elems.iter().for_each(|e| pattern_idents(e, out)),
        Pat::Slice(p) => p.elems.iter().for_each(|e| pattern_idents(e, out)),
        Pat::TupleStruct(p) => p.elems.iter().for_each(|e| pattern_idents(e, out)),
        Pat::Struct(p) => p.fields.iter().for_each(|f| pattern_idents(&f.pat, out)),
        Pat::Or(p) => p.cases.iter().for_each(|c| pattern_idents(c, out)),
        _ => {}
    }
}

/// Extract `T` from a `Stream<T>`-shaped type (any path ending in
/// `Stream<T>`).
fn stream_value_type(ty: &Type) -> syn::Result<Type> {
    if let Type::Path(p) = ty
        && let Some(seg) = p.path.segments.last()
        && seg.ident == "Stream"
        && let syn::PathArguments::AngleBracketed(args) = &seg.arguments
        && args.args.len() == 1
        && let Some(syn::GenericArgument::Type(inner)) = args.args.first()
    {
        return Ok(inner.clone());
    }
    Err(syn::Error::new(
        ty.span(),
        "nitro functions must return `Stream<T>` (or a tuple of `Stream<T>`s)",
    ))
}

/// Prefix for macro-generated intermediate node names. User stream bindings
/// starting with it are rejected (see [`ChainWalker::walk_chain`]), so a
/// generated name can never collide with a user identifier in the emission.
/// No leading underscore: the emission concatenates it after `__v_`/`__t_`/…,
/// and a leading `_` would produce a triple-underscore (non-snake-case) local.
const RESERVED_PREFIX: &str = "wf_anon_";

/// Builds the node list while walking fluent chains.
struct ChainWalker {
    nodes: Vec<NodeDef>,
    index_of: std::collections::HashMap<String, usize>,
    anon: usize,
}

impl ChainWalker {
    fn new() -> Self {
        Self {
            nodes: Vec::new(),
            index_of: std::collections::HashMap::new(),
            anon: 0,
        }
    }

    /// Push a node for op `method`, classifying `args`: `&stream` → edge,
    /// literal closure → by-value cycle config, anything else → plain `Cfg`.
    fn push_op(
        &mut self,
        name: Ident,
        method: Ident,
        receiver: Option<usize>,
        args: &[&Expr],
        turbofish: Option<&syn::AngleBracketedGenericArguments>,
    ) -> syn::Result<usize> {
        let mut refs: Vec<usize> = receiver.into_iter().collect();
        let mut plain: Vec<Expr> = Vec::new();
        let mut closure: Option<Expr> = None;
        for arg in args {
            if let Ok(edge) = self.stream_ref_arg(arg) {
                refs.push(edge);
            } else if matches!(arg, Expr::Closure(_)) {
                if closure.is_some() {
                    return Err(syn::Error::new(
                        method.span(),
                        format!(
                            "`.{method}(..)` has more than one literal closure argument; ops take \
                             at most one (bind extras to a `let` first)"
                        ),
                    ));
                }
                closure = Some((*arg).clone());
            } else {
                plain.push((*arg).clone());
            }
        }
        Ok(self.push_node(name, Some(method), refs, plain, closure, turbofish.cloned()))
    }

    fn push_node(
        &mut self,
        name: Ident,
        method: Option<Ident>,
        refs: Vec<usize>,
        plain: Vec<Expr>,
        closure: Option<Expr>,
        turbofish: Option<syn::AngleBracketedGenericArguments>,
    ) -> usize {
        let ix = self.nodes.len();
        self.nodes.push(NodeDef {
            name,
            method,
            refs,
            plain,
            closure,
            variadic: false,
            turbofish,
        });
        ix
    }

    /// Push the single variadic `combine` node behind `g.combine(&[a, b])`:
    /// every listed stream becomes an edge, and the node emits one `Burst` per
    /// instant carrying the value of each edge that ticked.
    ///
    /// Like `merge_all`'s, the argument must be a slice **literal** — the
    /// merged edges have to be visible to the macro, since a `Vec` built at
    /// runtime has no static shape for a compiled graph to emit. Unlike
    /// `merge_all` there is no receiver to prepend: `combine` treats all its
    /// inputs alike, which is exactly why it lives on the builder.
    fn push_combine(&mut self, name: Ident, method: &Ident, args: &[&Expr]) -> syn::Result<usize> {
        expect_arity(method, args, 1)?;
        let elems = match args[0] {
            Expr::Reference(r) => match &*r.expr {
                Expr::Array(a) => &a.elems,
                _ => return Err(combine_arg_error(args[0])),
            },
            Expr::Array(a) => &a.elems,
            _ => return Err(combine_arg_error(args[0])),
        };
        if elems.is_empty() {
            return Err(syn::Error::new(
                args[0].span(),
                "`combine(&[])` has no inputs to gather — it would be a source that never ticks",
            ));
        }
        let mut edges = Vec::with_capacity(elems.len());
        for elem in elems {
            edges.push(self.stream_ref_arg(elem)?);
        }
        let ix = self.push_node(
            name,
            Some(Ident::new("combine", method.span())),
            edges,
            vec![],
            None,
            None,
        );
        self.nodes[ix].variadic = true;
        Ok(ix)
    }

    /// Push the single n-ary `merge_n` node that fans `tails` back in, in
    /// supplied order (so the tie-break stays "earliest supplied that ticked
    /// wins"). One tail needs no merge at all — it *is* the result.
    fn push_merge_n(&mut self, name: Ident, span: proc_macro2::Span, tails: Vec<usize>) -> usize {
        if let [only] = tails[..] {
            return only;
        }
        let ix = self.push_node(
            name,
            Some(Ident::new("merge_n", span)),
            tails,
            vec![],
            None,
            None,
        );
        self.nodes[ix].variadic = true;
        ix
    }

    fn anon_name(&mut self, span: proc_macro2::Span) -> Ident {
        self.anon += 1;
        // `RESERVED_PREFIX` (rejected for user bindings in `walk_chain`) makes
        // these intermediate node names un-collidable with user stream names —
        // a user stream `anon1` no longer shares the emitted `__v_anon1` slot
        // with a generated intermediate.
        Ident::new(&format!("{RESERVED_PREFIX}{}", self.anon), span)
    }

    fn lookup(&self, ident: &Ident) -> syn::Result<usize> {
        self.index_of
            .get(&ident.to_string())
            .copied()
            .ok_or_else(|| {
                syn::Error::new(
                    ident.span(),
                    format!("`{ident}` is not a stream bound by an earlier `let` in this graph"),
                )
            })
    }

    /// An argument referencing another stream: `&name` for a stream bound
    /// by a `let`, or bare `name` for an input parameter (which is already
    /// a `&Stream<T>`, so re-borrowing it would be a needless borrow).
    fn stream_ref_arg(&self, arg: &Expr) -> syn::Result<usize> {
        if let Expr::Reference(r) = arg
            && let Expr::Path(p) = &*r.expr
            && let Some(ident) = p.path.get_ident()
        {
            return self.lookup(ident);
        }
        if let Expr::Path(p) = arg
            && let Some(ident) = p.path.get_ident()
        {
            return self.lookup(ident);
        }
        Err(syn::Error::new(
            arg.span(),
            "expected `&name` (or a bare input parameter name) referencing a stream",
        ))
    }

    /// Flatten one `let name = <chain>;` statement into nodes.
    ///
    /// `synthetic` marks a statement a composite's inlining produced, whose
    /// bound name is a macro-generated `wf_anon_c<k>_..` and so allowed the
    /// reserved prefix a user binding is refused.
    fn walk_statement(
        &mut self,
        bound_name: &Ident,
        expr: &Expr,
        builder: &Ident,
        synthetic: bool,
    ) -> syn::Result<()> {
        // Collect the chain: innermost receiver first.
        let mut calls: Vec<(
            &Ident,
            Vec<&Expr>,
            Option<&syn::AngleBracketedGenericArguments>,
        )> = Vec::new();
        let mut cur = expr;
        loop {
            match cur {
                Expr::MethodCall(mc) => {
                    calls.push((&mc.method, mc.args.iter().collect(), mc.turbofish.as_ref()));
                    cur = &mc.receiver;
                }
                Expr::Path(p) => {
                    let Some(root) = p.path.get_ident() else {
                        return Err(syn::Error::new(
                            p.span(),
                            "chain root must be the builder or a bound stream name",
                        ));
                    };
                    calls.reverse();
                    return self.walk_chain(
                        bound_name,
                        root,
                        builder,
                        &calls,
                        expr.span(),
                        synthetic,
                    );
                }
                other => {
                    return Err(syn::Error::new(
                        other.span(),
                        "expected a fluent method chain rooted at the builder or a bound stream",
                    ));
                }
            }
        }
    }

    fn walk_chain(
        &mut self,
        bound_name: &Ident,
        root: &Ident,
        builder: &Ident,
        calls: &[(
            &Ident,
            Vec<&Expr>,
            Option<&syn::AngleBracketedGenericArguments>,
        )],
        span: proc_macro2::Span,
        synthetic: bool,
    ) -> syn::Result<()> {
        let mut calls = calls.iter().peekable();

        // Resolve the chain's starting node: either a source call on the
        // builder, or a previously bound stream.
        let mut cur: usize = if root == builder {
            let Some((method, args, turbofish)) = calls.next() else {
                return Err(syn::Error::new(
                    span,
                    "the builder must be followed by a source call",
                ));
            };
            let name = if calls.peek().is_none() {
                bound_name.clone()
            } else {
                self.anon_name(method.span())
            };
            if *method == "combine" {
                // The one builder-rooted call that is *not* a source:
                // `g.combine(&[a, b])` fans several already-bound streams into
                // one burst, so it has edges but no receiver. Spelled here
                // exactly as it is fluently — `combine` lives on the builder
                // rather than on a stream because no input is privileged, and
                // making `nitro!` spell it differently would be a second name
                // for one op.
                self.push_combine(name, method, args)?
            } else {
                // A builder method that is fluent-only — `g.feedback::<T>()`,
                // `g.feedback_loop(..)` — is refused with its advice here, as
                // a stream method is in `apply_call`; past this point it would
                // die on an unresolved `__WF_OP_*` forwarder instead.
                if let Some(msg) = non_op_method_advice(&method.to_string()) {
                    return Err(syn::Error::new(method.span(), msg));
                }
                // Sources go through the same forwarder mechanism as
                // combinators — `.ticker(..)`, `.constant(..)`, or any user
                // source with `#[op]`-generated forwarders. No receiver, so no
                // edges (a `&stream` argument still classifies as an edge,
                // which a source's forwarder arity will reject).
                self.push_op(name, (*method).clone(), None, args, *turbofish)?
            }
        } else {
            self.lookup(root)?
        };

        // Each further method call appends node(s) consuming `cur`. Most
        // combinators push a single node; `map_n` / `fan` expand to several
        // (bounded compile-time repetition — the DAG stays static).
        while let Some(call) = calls.next() {
            let (method, args, turbofish) = (call.0, &call.1, call.2);
            let name = if calls.peek().is_none() {
                bound_name.clone()
            } else {
                self.anon_name(method.span())
            };
            cur = self.apply_call(cur, method, args, name, turbofish)?;
        }

        if !synthetic && bound_name.to_string().starts_with(RESERVED_PREFIX) {
            return Err(syn::Error::new(
                bound_name.span(),
                format!(
                    "`{bound_name}` uses the reserved `{RESERVED_PREFIX}` prefix — it is used for \
                     macro-generated intermediate node names; pick another name"
                ),
            ));
        }
        if self.index_of.insert(bound_name.to_string(), cur).is_some() {
            return Err(syn::Error::new(
                bound_name.span(),
                format!("`{bound_name}` is bound twice"),
            ));
        }
        Ok(())
    }

    /// Dispatch one fluent method call onto tail `cur`, pushing the node(s)
    /// it expands to and returning the new tail. Exactly **two** names are
    /// known to the macro — `map_n` and `fan`, the topology combinators
    /// (they create N nodes, which no per-node mechanism can express, and
    /// their counts must be literals so the DAG stays static). Every other
    /// method — built-in or user-defined — is one op node dispatched
    /// through its forwarders.
    fn apply_call(
        &mut self,
        cur: usize,
        method: &Ident,
        args: &[&Expr],
        name: Ident,
        turbofish: Option<&syn::AngleBracketedGenericArguments>,
    ) -> syn::Result<usize> {
        // Names reserved by `Stream`'s inherent interface would resolve
        // differently in ordinary fluent wiring and compiled emission. Other
        // deliberately-fluent-only methods resolve on `Stream` but have no
        // forwarders, producing only unresolved `__WF_OP_*` internals. Reject
        // both closed sets with a diagnostic at the method call.
        if let Some(msg) = non_op_method_advice(&method.to_string()) {
            return Err(syn::Error::new(method.span(), msg));
        }
        Ok(match method.to_string().as_str() {
            // Bounded repetition sugar. `map_n(N, f)` unrolls to N chained
            // `map`s; `fan(N, |s| <sub-chain>)` builds N copies of a sub-chain
            // rooted at the current tail and merges them. Both take a literal
            // count so the emitted DAG stays static.
            "map_n" => {
                expect_arity(method, args, 2)?;
                let n = parse_static_count(method, args[0])?;
                let f = args[1];
                let map = Ident::new("map", method.span());
                let mut tail = cur;
                for k in 0..n {
                    let node_name = if k + 1 == n {
                        name.clone()
                    } else {
                        self.anon_name(method.span())
                    };
                    tail = self.push_op(node_name, map.clone(), Some(tail), &[f], None)?;
                }
                tail
            }
            "fan" => {
                expect_arity(method, args, 2)?;
                let n = parse_static_count(method, args[0])?;
                if n == 0 {
                    return Err(syn::Error::new(
                        args[0].span(),
                        "`.fan(0, ..)` requires at least one branch",
                    ));
                }
                let Expr::Closure(closure) = args[1] else {
                    return Err(syn::Error::new(
                        args[1].span(),
                        "`.fan(n, |s| ..)` second argument must be a closure taking the \
                         per-branch source stream",
                    ));
                };
                if closure.inputs.len() != 1 {
                    return Err(syn::Error::new(
                        closure.span(),
                        "the `.fan` closure must take exactly one parameter (the per-branch \
                         source stream)",
                    ));
                }
                let mut params = Vec::new();
                pattern_idents(&closure.inputs[0], &mut params);
                let Some(param) = params.first().cloned() else {
                    return Err(syn::Error::new(
                        closure.inputs[0].span(),
                        "the `.fan` closure parameter must be a simple name",
                    ));
                };
                let tails: Vec<usize> = (0..n)
                    .map(|_| self.walk_template(&param, cur, &closure.body))
                    .collect::<syn::Result<_>>()?;
                // Fan the branch tails back in through one n-ary merge, as the
                // fluent `fan` does — "first supplied that ticked wins", and a
                // 256-way fan stays 1 merge node deep instead of 255.
                self.push_merge_n(name, method.span(), tails)
            }
            // The n-ary merge, spelled as the fluent method: its argument is a
            // slice *literal* of stream references, which the generic arm
            // cannot classify (a `&[..]` expression is not a `&stream` edge),
            // so its elements are destructured into edges here.
            "merge_all" => {
                expect_arity(method, args, 1)?;
                let elems = match args[0] {
                    Expr::Reference(r) => match &*r.expr {
                        Expr::Array(a) => &a.elems,
                        _ => return Err(merge_all_arg_error(args[0])),
                    },
                    Expr::Array(a) => &a.elems,
                    _ => return Err(merge_all_arg_error(args[0])),
                };
                let mut tails = vec![cur];
                for elem in elems {
                    tails.push(self.stream_ref_arg(elem)?);
                }
                self.push_merge_n(name, method.span(), tails)
            }
            // Everything else — built-in or user op — dispatches through its
            // naming-convention forwarders. A typo (or an op with no
            // forwarders in scope) fails as an unresolved
            // `__wf_op_<name>_cycle`, spanned at this method.
            _ => self.push_op(name, method.clone(), Some(cur), args, turbofish)?,
        })
    }

    /// Walk a `fan` sub-chain template: a fluent chain rooted at the closure
    /// parameter `param`, which resolves to node `root` (the fan source).
    /// Returns the tail node index without binding a user name — every node is
    /// anonymous, since the branch tails are consumed by the merge.
    fn walk_template(&mut self, param: &Ident, root: usize, body: &Expr) -> syn::Result<usize> {
        let mut calls: Vec<(
            &Ident,
            Vec<&Expr>,
            Option<&syn::AngleBracketedGenericArguments>,
        )> = Vec::new();
        let mut cur_expr = body;
        let root_ident = loop {
            match cur_expr {
                Expr::MethodCall(mc) => {
                    calls.push((&mc.method, mc.args.iter().collect(), mc.turbofish.as_ref()));
                    cur_expr = &mc.receiver;
                }
                Expr::Path(p) => {
                    let Some(root_ident) = p.path.get_ident() else {
                        return Err(syn::Error::new(
                            p.span(),
                            "`.fan` sub-chain must be rooted at the closure parameter",
                        ));
                    };
                    break root_ident;
                }
                other => {
                    return Err(syn::Error::new(
                        other.span(),
                        "`.fan` closure body must be a fluent method chain rooted at its parameter",
                    ));
                }
            }
        };
        if root_ident != param {
            return Err(syn::Error::new(
                root_ident.span(),
                format!("`.fan` sub-chain must start from its parameter `{param}`"),
            ));
        }
        calls.reverse();
        let mut cur = root;
        for call in &calls {
            let (method, args, turbofish) = (call.0, &call.1, call.2);
            let anon = self.anon_name(method.span());
            cur = self.apply_call(cur, method, args, anon, turbofish)?;
        }
        Ok(cur)
    }
}

/// Advice for a method name that deliberately cannot identify a `nitro!` op,
/// or `None` for anything else.
///
/// This is **not** the per-op dispatch table the design removed (see
/// `docs/decisions/macro-extensibility-decision.md`). That table listed the ops the macro
/// *supports*, so it grew with every op added and was the thing that could
/// drift. This list is its complement and is **closed**: `Stream`'s inherent
/// op-name collisions — every public method of its `impl<T> Stream<T>` plus
/// `clone` — and the fluent methods that cannot be ops, mirroring the
/// documented fluent-only allowlist in `tests/op_completeness.rs`. Adding an op
/// never touches it; dispatch still resolves by naming convention alone.
///
/// The inherent half is closed **only while it tracks `fluent.rs`**: it shipped
/// naming `clone` / `handle` / `wire` alone, which left `graph`, `value_slot`,
/// `build` and `upstream` falling through to exactly the leaked `__WF_OP_*`
/// failure described below. `.build()` was the costly omission — `Stream::build`
/// is the documented way to close a fluent chain (`.print().build().run(..)`),
/// so it is the one a user is most likely to carry into a `nitro!` block by
/// habit. Add a method to `impl<T> Stream<T>` and it belongs here too.
///
/// The fluent-only half is deliberately short, and got shorter: `not` and
/// `collapse` were here until they were promoted to real ops ([`ops::Not`] /
/// [`ops::Collapse`]) and began working in `nitro!` outright — the same move
/// `count`, `accumulate` and `merge_all` made before them. **Promoting is the
/// preferred fix; this list is for what is left**: `split` yields two outputs
/// where an `Op` has one `Out`, `feedback` is a cycle straight-line compiled
/// emission cannot express, and `collapse_accumulate` / `filter_none` /
/// `filter_map` are one-liners over `fold` / `map_filter`, both already ops —
/// so the primitive is what a compiled graph should spell.
///
/// It exists purely for diagnostics and collision hygiene. An inherent method
/// name could otherwise mean one thing in the ordinary `wire()` function and
/// a same-named user op in compiled emission. The other methods resolve fine
/// fluently but have no `__wf_op_<name>_*` forwarders, so the expansion fails
/// with two or three `cannot find value __WF_OP_<NAME>_…` errors — internal
/// symbols, each carrying a nonsense "a constant with a similar name exists"
/// suggestion (`.split()` → `.__WF_OP_SAMPLE_PASSIVE()`), and, because the
/// method *does* exist on `Stream`, **no** `no method named` error to point at
/// the real problem. Both sets are known and finite.
///
/// A genuine typo still falls through to the forwarder errors — the macro cannot
/// know the open set of user-defined ops, which is the whole point of the
/// design.
fn non_op_method_advice(method: &str) -> Option<String> {
    // Every public method of `impl<T> Stream<T>` in `fluent.rs`, plus the
    // `Clone` impl. Kept in that order so the two can be diffed by eye when a
    // method is added there — an addition that is *not* mirrored here reopens
    // the leaked-`__WF_OP_*` failure this closes.
    let inherent = match method {
        "clone" => Some((
            ".clone()",
            "it clones the fluent stream handle rather than adding a graph node",
        )),
        "handle" => Some((
            ".handle()",
            "it exposes the interpreted runner handle rather than adding a graph node",
        )),
        "graph" => Some((
            ".graph()",
            "it returns the `GraphBuilder` this stream belongs to rather than adding a graph node",
        )),
        "wire" => Some((
            ".wire(..)",
            "it is the low-level fluent extension hook rather than a named graph op",
        )),
        "value_slot" | "__slot" => Some((
            ".value_slot()",
            "it hands out the stream's value slot for a `custom_node` to read, rather than \
             adding a graph node",
        )),
        "build" => Some((
            ".build()",
            "it consumes the whole graph into a `Runner` rather than adding a graph node — a \
             `nitro!` block wires the graph, and the caller builds and runs it (`.build()` \
             may only end a builder face's chain, `stream.wire_<face>(..)…build()`)",
        )),
        "upstream" => Some((
            ".upstream()",
            "it erases the stream to a `custom_node` edge rather than adding a graph node",
        )),
        _ => None,
    };
    if let Some((call, inherent)) = inherent {
        return Some(format!(
            "`{call}` is reserved by `Stream`'s inherent interface and cannot be used as a \
             `nitro!` op name: {inherent}"
        ));
    }

    let advice = match method {
        // `not` and `collapse` were here until they became real ops
        // (`ops::Not` / `ops::Collapse`) and started working in `nitro!`
        // outright. What is left is what *cannot* be promoted: `split` has two
        // outputs where an `Op` has one, `feedback` is a cycle, and the last
        // three are one-liners over a primitive that is already an op.
        "split" => {
            "it is sugar over two `map`s — bind them separately: \
             `let a = pairs.map(|t| t.0.clone()); let b = pairs.map(|t| t.1.clone());`"
        }
        "collapse_accumulate" => {
            "it is sugar over `fold` — spell the primitive: \
             `.fold(Vec::new(), |acc, burst| acc.extend(burst.iter().cloned()))`. Like \
             `accumulate`, it grows for the whole run, so it is a test instrument rather \
             than an output edge"
        }
        "filter_none" => {
            "it is sugar over `map_filter` — spell the primitive: \
             `.map_filter(|opt| match opt.clone() { Some(v) => (v, true), None => \
             (Default::default(), false) })`"
        }
        "filter_map" => {
            "it is sugar over `map_filter` — spell the primitive, carrying the \
             emit decision beside the value: \
             `.map_filter(|v| match f(v) { Some(out) => (out, true), None => \
             (Default::default(), false) })`"
        }
        "feedback" | "feedback_loop" => {
            "it closes a cycle in the DAG, which straight-line compiled emission \
             cannot express; keep the feedback loop at the fluent layer and feed a \
             compiled island through its inputs"
        }
        _ => return None,
    };
    Some(format!(
        "`.{method}(..)` has no `nitro!` forwarder, so it cannot appear in a \
         compiled graph: {advice}"
    ))
}

/// Parse a `map_n` / `fan` repeat count: it must be an integer literal so the
/// unrolled DAG is known at expansion time.
fn parse_static_count(method: &Ident, arg: &Expr) -> syn::Result<usize> {
    if let Expr::Lit(lit) = arg
        && let syn::Lit::Int(int) = &lit.lit
    {
        return int.base10_parse::<usize>();
    }
    Err(syn::Error::new(
        arg.span(),
        format!("`.{method}(..)` repeat count must be an integer literal — the DAG must be static"),
    ))
}

fn expect_arity(method: &Ident, args: &[&Expr], want: usize) -> syn::Result<()> {
    if args.len() == want {
        Ok(())
    } else {
        Err(syn::Error::new(
            method.span(),
            format!(
                "`.{method}(..)` takes {want} argument(s), got {}",
                args.len()
            ),
        ))
    }
}

/// The `merge_all` bad-argument error. Its fan-in must be spelled as a slice
/// literal of stream references so the macro can see the individual edges; a
/// runtime-built slice would make the DAG non-static, like a non-literal
/// `map_n` count.
fn combine_arg_error(arg: &Expr) -> syn::Error {
    syn::Error::new(
        arg.span(),
        "`combine(..)` takes a slice literal of stream references — \
         `g.combine(&[a, b])` — so the gathered edges are visible statically",
    )
}

fn merge_all_arg_error(arg: &Expr) -> syn::Error {
    syn::Error::new(
        arg.span(),
        "`.merge_all(..)` takes a slice literal of stream references — \
         `merge_all(&[&a, &b])` — so the merged edges are visible statically",
    )
}

/// How many composite calls one `nitro!` body may inline, nested ones
/// included — a bound that only a composite calling itself can reach.
const COMPOSITE_LIMIT: usize = 256;

/// `nitro!`'s input: the wiring function, and the composite definitions
/// earlier passes collected — `@composites [..]`, which only `composite!`
/// writes (see [`composite`]).
struct NitroInput {
    composites: Vec<composite::Def>,
    wire_fn: ItemFn,
}

impl Parse for NitroInput {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut composites = Vec::new();
        if input.peek(Token![@]) {
            input.parse::<Token![@]>()?;
            let tag: Ident = input.parse()?;
            if tag != "composites" {
                return Err(syn::Error::new(tag.span(), "expected `@composites [..]`"));
            }
            let content;
            syn::bracketed!(content in input);
            while !content.is_empty() {
                composites.push(content.parse()?);
            }
        }
        let wire_fn: ItemFn = input.parse()?;
        if !input.is_empty() {
            return Err(input.error("nitro! takes exactly one function definition"));
        }
        Ok(Self {
            composites,
            wire_fn,
        })
    }
}

impl NitroInput {
    /// The first composite the graph — or a composite it calls — has no
    /// definition for yet, as the call site's method ident.
    ///
    /// Mirrors the walk [`NitroDef::new`] does, as far as it needs to: a
    /// `let` whose pattern is a tuple and whose chain is rooted at the builder
    /// or a stream is a composite call, and the names it and every other
    /// wiring `let` bind are streams later chains may root at.
    fn missing_composite(&self) -> Option<Ident> {
        let defs: HashMap<String, &composite::Def> = self
            .composites
            .iter()
            .map(|c| (c.name().to_string(), c))
            .collect();
        let scan = |roots: Vec<String>, stmts: &[Stmt]| -> Option<Ident> {
            let mut streams: HashSet<String> = roots.into_iter().collect();
            for stmt in stmts {
                let Stmt::Local(local) = stmt else { continue };
                let Some(init) = &local.init else { continue };
                let Some(root) = chain_root(&init.expr) else {
                    continue;
                };
                if !streams.contains(&root.to_string()) {
                    continue;
                }
                // A builder chain needs its builder face, then the face its
                // `build` arm calls when that is bound to a tuple.
                if let Some((_, face, _, named)) = composite::builder_chain(&init.expr) {
                    match defs.get(&face.to_string()) {
                        None => return Some(face.clone()),
                        Some(composite::Def::Builder(b)) if matches!(local.pat, Pat::Tuple(_)) => {
                            let named: Vec<&Ident> = named.iter().map(|(m, _)| *m).collect();
                            if let Ok(target) = b.target(&named)
                                && !defs.contains_key(&target.to_string())
                            {
                                return Some(target.clone());
                            }
                        }
                        Some(_) => {}
                    }
                } else if matches!(local.pat, Pat::Tuple(_))
                    && let Ok((_, method, _)) = composite::composite_call(&init.expr)
                    && !defs.contains_key(&method.to_string())
                {
                    return Some(method.clone());
                }
                let mut bound = Vec::new();
                pattern_idents(&local.pat, &mut bound);
                streams.extend(bound.iter().map(Ident::to_string));
            }
            None
        };
        let fn_roots = self
            .wire_fn
            .sig
            .inputs
            .iter()
            .filter_map(|arg| match arg {
                syn::FnArg::Typed(t) => match &*t.pat {
                    Pat::Ident(p) => Some(p.ident.to_string()),
                    _ => None,
                },
                syn::FnArg::Receiver(_) => None,
            })
            .collect();
        scan(fn_roots, &self.wire_fn.block.stmts).or_else(|| {
            self.composites.iter().find_map(|c| match c {
                composite::Def::Face(f) => {
                    scan(f.stream_params().map(Ident::to_string).collect(), f.body())
                }
                composite::Def::Builder(_) => None,
            })
        })
    }

    /// The round trip for `method`: call its shell with this whole input, so
    /// the shell hands its definition back to the next pass.
    fn callback(&self, method: &Ident) -> TokenStream2 {
        let shell = composite::shell(method);
        let known = &self.composites;
        let wire_fn = &self.wire_fn;
        quote! { #shell! { @nitro #method [ #(#known)* ] #wire_fn } }
    }
}

impl NitroDef {
    fn new(input: NitroInput) -> syn::Result<Self> {
        let NitroInput {
            composites,
            wire_fn,
        } = input;
        let sig = &wire_fn.sig;
        if !sig.generics.params.is_empty() || sig.generics.where_clause.is_some() {
            return Err(syn::Error::new(
                sig.generics.span(),
                "nitro functions cannot be generic",
            ));
        }
        if sig.asyncness.is_some() || sig.constness.is_some() || sig.unsafety.is_some() {
            return Err(syn::Error::new(
                sig.span(),
                "nitro functions must be plain `fn`s",
            ));
        }

        // The first parameter is the builder; its name roots source chains.
        // Any further parameters are input streams (`name: &Stream<T>`) —
        // the graph's edges in, roots for combinator chains.
        let mut params = sig.inputs.iter();
        let Some(syn::FnArg::Typed(builder_param)) = params.next() else {
            return Err(syn::Error::new(
                sig.inputs.span(),
                "nitro functions take the builder as their first parameter, e.g. \
                 `g: &GraphBuilder`",
            ));
        };
        let Pat::Ident(builder_pat) = &*builder_param.pat else {
            return Err(syn::Error::new(
                builder_param.pat.span(),
                "the builder parameter must be a plain name",
            ));
        };
        let builder = builder_pat.ident.clone();
        let builder_by_ref = matches!(&*builder_param.ty, Type::Reference(_));

        let mut inputs: Vec<(Ident, Type)> = Vec::new();
        for param in params {
            let syn::FnArg::Typed(param) = param else {
                return Err(syn::Error::new(
                    param.span(),
                    "nitro functions take no self",
                ));
            };
            let Pat::Ident(pat) = &*param.pat else {
                return Err(syn::Error::new(
                    param.pat.span(),
                    "stream parameters must be plain names",
                ));
            };
            let Type::Reference(reference) = &*param.ty else {
                return Err(syn::Error::new(
                    param.ty.span(),
                    "stream parameters must be taken by reference: `name: &Stream<T>`",
                ));
            };
            let value_ty = stream_value_type(&reference.elem)?;
            inputs.push((pat.ident.clone(), value_ty));
        }

        // Output value types from the return type.
        let ReturnType::Type(_, ret_ty) = &sig.output else {
            return Err(syn::Error::new(
                sig.span(),
                "nitro functions must return `Stream<T>` (or a tuple of `Stream<T>`s)",
            ));
        };
        let out_types: Vec<Type> = match &**ret_ty {
            Type::Tuple(t) => t
                .elems
                .iter()
                .map(stream_value_type)
                .collect::<syn::Result<_>>()?,
            other => vec![stream_value_type(other)?],
        };

        // Walk the body. A `let` whose initialiser is a method chain rooted
        // at the builder or a known stream is graph wiring; every other
        // statement is arbitrary passthrough code (config computation,
        // helpers) — re-emitted into both expansions — provided it does not
        // touch graph identifiers (wiring hidden in arbitrary code would
        // build nodes `compiled()` cannot see).
        let mut walker = ChainWalker::new();
        // Input streams are pseudo-nodes: chains may root at them, and the
        // `nested` expansion reads their value/tick from the outer graph.
        for (name, _) in &inputs {
            let ix = walker.push_node(name.clone(), None, vec![], vec![], None, None);
            walker.index_of.insert(name.to_string(), ix);
        }
        let mut passthrough: Vec<(usize, Stmt)> = Vec::new();
        let mut passthrough_names = std::collections::HashSet::new();
        // The tail expression names the returned stream binding(s).
        let mut stmts = wire_fn.block.stmts.clone();
        let tail = match stmts.pop() {
            Some(Stmt::Expr(expr, None)) => Some(expr),
            other => {
                stmts.extend(other);
                None
            }
        };
        let defs: HashMap<String, &composite::Def> = composites
            .iter()
            .map(|c| (c.name().to_string(), c))
            .collect();
        let mut inlined = 0usize;
        // A worklist rather than a loop over the body: a composite call is
        // replaced in place by its inlined statements (flagged synthetic),
        // which may themselves call composites.
        let mut work: std::collections::VecDeque<(Stmt, bool)> =
            stmts.into_iter().map(|s| (s, false)).collect();
        while let Some((stmt, synthetic)) = work.pop_front() {
            // Is this a wiring statement?
            if let Stmt::Local(local) = &stmt
                && let Some(init) = &local.init
                && let Some(root) = chain_root(&init.expr)
                && (*root == builder || walker.index_of.contains_key(&root.to_string()))
            {
                // A chain ending in `.build()` is a builder face: rewrite it
                // into its defaults and the one face call its arm names.
                if let Some((receiver, face, open, named)) = composite::builder_chain(&init.expr) {
                    let Some(composite::Def::Builder(def)) = defs.get(&face.to_string()) else {
                        return Err(syn::Error::new(
                            face.span(),
                            format!(
                                "a chain ending in `.build()` is a builder face, and no builder \
                                 face `{face}` reached `nitro!` — its shell `{}!` must hand one \
                                 back through `composite!`",
                                composite::shell(face)
                            ),
                        ));
                    };
                    if !synthetic {
                        let mut names = Vec::new();
                        pattern_idents(&local.pat, &mut names);
                        if let Some(out) = names
                            .iter()
                            .find(|n| n.to_string().starts_with(RESERVED_PREFIX))
                        {
                            return Err(syn::Error::new(
                                out.span(),
                                format!(
                                    "`{out}` uses the reserved `{RESERVED_PREFIX}` prefix — it is \
                                     used for macro-generated intermediate node names; pick \
                                     another name"
                                ),
                            ));
                        }
                    }
                    inlined += 1;
                    if inlined > COMPOSITE_LIMIT {
                        return Err(syn::Error::new(
                            face.span(),
                            format!("more than {COMPOSITE_LIMIT} composite calls inlined"),
                        ));
                    }
                    let body = def.inline(
                        receiver,
                        &builder,
                        &open,
                        &named,
                        &local.pat,
                        inlined,
                        |id| walker.index_of.contains_key(&id.to_string()),
                    )?;
                    for s in body.into_iter().rev() {
                        work.push_front((s, true));
                    }
                    continue;
                }
                // A tuple binds a composite's outputs: inline its body.
                if let Some(outs) = composite::tuple_outs(&local.pat) {
                    let outs = outs?;
                    // A user's outputs, though the statements binding them
                    // come out of the inlining: the reserved prefix is refused
                    // here, where they are still the user's. (A nested call's
                    // outputs are its caller's renamed bindings.)
                    if let Some(out) = outs
                        .iter()
                        .flatten()
                        .filter(|_| !synthetic)
                        .find(|o| o.to_string().starts_with(RESERVED_PREFIX))
                    {
                        return Err(syn::Error::new(
                            out.span(),
                            format!(
                                "`{out}` uses the reserved `{RESERVED_PREFIX}` prefix — it is used \
                                 for macro-generated intermediate node names; pick another name"
                            ),
                        ));
                    }
                    let (receiver, method, args) = composite::composite_call(&init.expr)?;
                    let Some(composite::Def::Face(def)) = defs.get(&method.to_string()) else {
                        return Err(syn::Error::new(
                            method.span(),
                            format!(
                                "no definition of composite `{method}` reached `nitro!` — its \
                                 shell `{}!` must hand it back through `composite!`",
                                composite::shell(method)
                            ),
                        ));
                    };
                    inlined += 1;
                    if inlined > COMPOSITE_LIMIT {
                        return Err(syn::Error::new(
                            method.span(),
                            format!(
                                "more than {COMPOSITE_LIMIT} composite calls inlined — does \
                                 `{method}` call itself?"
                            ),
                        ));
                    }
                    let body = def.inline(receiver, &builder, &args, &outs, inlined, |id| {
                        walker.index_of.contains_key(&id.to_string())
                    })?;
                    for s in body.into_iter().rev() {
                        work.push_front((s, true));
                    }
                    continue;
                }
                let Pat::Ident(pat) = &local.pat else {
                    return Err(syn::Error::new(
                        local.pat.span(),
                        "bind each stream chain to a plain name (or a composite's outputs to a \
                         tuple of them)",
                    ));
                };
                walker.walk_statement(&pat.ident, &init.expr, &builder, synthetic)?;
                continue;
            }
            // Passthrough: arbitrary non-wiring code.
            let tokens = quote! { #stmt };
            if let Some(bad) = offending_graph_ident(tokens, &builder, &walker.index_of) {
                return Err(syn::Error::new(
                    bad.span(),
                    format!(
                        "`{bad}` (the builder or a bound stream name) may only appear in \
                         straight-line wiring `let name = <chain>;` statements, not inside other \
                         code — compiled() could not see nodes built there"
                    ),
                ));
            }
            if let Stmt::Local(local) = &stmt {
                let mut bound = Vec::new();
                pattern_idents(&local.pat, &mut bound);
                for ident in bound {
                    if !passthrough_names.insert(ident.to_string()) {
                        return Err(syn::Error::new(
                            ident.span(),
                            format!(
                                "`{ident}` shadows an earlier binding — shadowing is not \
                                 supported inside nitro! (compiled() inlines closures after \
                                 all statements run, so the engines would disagree on which \
                                 binding a closure captures)"
                            ),
                        ));
                    }
                }
            }
            passthrough.push((walker.nodes.len(), stmt));
        }
        let Some(tail) = tail.as_ref() else {
            return Err(syn::Error::new(
                wire_fn.block.span(),
                "the body must end with the returned stream name(s), e.g. `sum` or `(a, b)`",
            ));
        };
        let out_names: Vec<Ident> = match tail {
            Expr::Path(p) if p.path.get_ident().is_some() => {
                vec![p.path.get_ident().cloned().expect("checked above")]
            }
            Expr::Tuple(t) => t
                .elems
                .iter()
                .map(|e| {
                    if let Expr::Path(p) = e
                        && let Some(ident) = p.path.get_ident()
                    {
                        Ok(ident.clone())
                    } else {
                        Err(syn::Error::new(
                            e.span(),
                            "tail tuple elements must be bound stream names",
                        ))
                    }
                })
                .collect::<syn::Result<_>>()?,
            other => {
                return Err(syn::Error::new(
                    other.span(),
                    "the tail expression must be a bound stream name or a tuple of them",
                ));
            }
        };
        if out_names.len() != out_types.len() {
            return Err(syn::Error::new(
                tail.span(),
                format!(
                    "the return type declares {} output stream(s) but the tail names {}",
                    out_types.len(),
                    out_names.len()
                ),
            ));
        }
        // Resolve each tail name to the *actual node* it names, then use that
        // node's own name for the value/tick slots. A bare alias (`let out =
        // acc;`) makes `out` an alias for `acc`'s node with no node of its own,
        // so `__v_out` would be undefined compiled/nested — resolving to the
        // node name (`acc`) makes it reference the real slot in all three paths.
        let mut resolved_out_names: Vec<Ident> = Vec::with_capacity(out_names.len());
        for name in &out_names {
            let Some(&ix) = walker.index_of.get(&name.to_string()) else {
                return Err(syn::Error::new(
                    name.span(),
                    format!("`{name}` is not a stream bound by a `let` in this body"),
                ));
            };
            if walker.nodes[ix].is_input() {
                return Err(syn::Error::new(
                    name.span(),
                    format!(
                        "`{name}` is an input parameter — outputs must be streams built \
                             in this body"
                    ),
                ));
            }
            resolved_out_names.push(walker.nodes[ix].name.clone());
        }
        let out_names = resolved_out_names;
        if !inputs.is_empty() && out_names.len() != 1 {
            return Err(syn::Error::new(
                tail.span(),
                "a graph with input streams must return exactly one `Stream<T>` — it expands \
                 to a single `nested` node, which has one output",
            ));
        }

        Ok(NitroDef {
            name: sig.ident.clone(),
            builder_by_ref,
            inputs,
            outs: out_names.into_iter().zip(out_types).collect(),
            nodes: walker.nodes,
            passthrough,
            wire_fn,
        })
    }
}

/// See the crate docs: fluent wiring in, `interpreted()` + `compiled()` out.
#[proc_macro]
pub fn nitro(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as NitroInput);
    if let Some(method) = input.missing_composite() {
        return input.callback(&method).into();
    }
    let def = match NitroDef::new(input) {
        Ok(def) => def,
        Err(e) => return e.to_compile_error().into(),
    };
    let out = expand(&def);
    if std::env::var_os("NITRO_DEBUG").is_some() {
        eprintln!("=== nitro! {} ===\n{}", def.name, out);
    }
    out.into()
}

/// A composite face's definition, handed to `nitro!` by the face's
/// `macro_rules!` shell — see the [`composite`](mod@composite) module docs for
/// the shell and the inlining. `composite! { [define] fn .. }` emits the
/// function itself; the `@nitro` callback form is what `nitro!` writes.
#[proc_macro]
pub fn composite(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as composite::CompositeInput);
    composite::expand(input)
        .unwrap_or_else(|e| e.to_compile_error())
        .into()
}

/// `#[op(build = <name>)]` — attribute on an `impl Op for X` block that also
/// emits the interpreted engine's `Builder::<name>` wiring method, so an op's
/// semantics and its interpreted entry point are single-sourced.
///
/// The generated method takes one `Handle` parameter per edge of the op's
/// `type In<'a>`, in order, then the op's `Cfg` (omitted when it is `()`), and
/// returns the output `Handle`. It covers every `In` shape the macro parses:
/// **sources** (`In = ()`), **single- and multi-input** ops, edges read with
/// their **tick flag** (`(&'a T, bool)` — `delay`, `merge`), any per-edge
/// **`passive` mask**, the op's **`start` / `stop` / `teardown` hooks**, and —
/// with `init_arg` — a **seeded accumulator** whose state and value slot come
/// from a call-site argument rather than `Default`. Node labels derive from
/// `type_name::<X>()` rather than a hand-written string.
///
/// `no_builder` opts out, for ops whose interpreted *signature* deliberately
/// differs from their shape: `bimap`/`trimap` take runtime active/passive
/// flags rather than a compile-time mask, and `with_time` seeds its value slot
/// from the input's current value so it never requires `Out: Default`.
#[proc_macro_attribute]
pub fn op(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = parse_macro_input!(attr as OpArgs);
    let imp = parse_macro_input!(item as ItemImpl);
    match expand_op(&args, &imp) {
        Ok(extra) => quote! { #imp #extra }.into(),
        Err(e) => {
            let e = e.to_compile_error();
            quote! { #imp #e }.into()
        }
    }
}

/// Parsed `#[op(...)]` arguments:
///
/// - `build = <name>` — the fluent/graph method name (required, first);
/// - `fluent` — also emit `__wf_fluent_<name>!`, a `macro_rules!` that writes
///   this op's fluent extension-trait *method* (see [`expand_fluent`]); invoke
///   it in the trait's `impl` block. The op's `In` decides the receiver and so
///   the invocation form — `__wf_fluent_<name>!(T);` when edge 0 is a type
///   parameter, `__wf_fluent_<name>!();` for a concrete edge 0 or a source.
///   Needs the generated `Builder` method, so it is incompatible with
///   `no_builder`;
/// - `no_builder` — skip the interpreted `Builder` method, for the few ops
///   whose hand-written wiring has a deliberately different signature
///   (`bimap`/`trimap`, `with_time`);
/// - `explicit = S` (or `explicit = [S, T]`) — type parameters the **call
///   site** supplies by turbofish, because nothing in `Cfg` / `In` / `Out`
///   mentions them so inference cannot reach them. The latency stamps are the
///   motivating case: `Stamp<P, S>` names its stage only in a `PhantomData`,
///   and `.stamp::<quote::produce>()` carries it as a *type* while `nitro!`'s
///   dispatch forwards *values*.
///
///   Each forwarder gains a **leading `PhantomData<(S, ..)>` parameter** and
///   the emission passes `PhantomData::<the_args>`, so the type crosses as a
///   value and inference resolves the parameter from an argument like any
///   other. It is deliberately *not* a turbofish on the forwarder: Rust wants
///   all of a function's type arguments or none, and this macro never learns
///   a forwarder's arity — it only ever sees a method-name token, which is the
///   whole point of the naming-convention design. An op declared `explicit`
///   must always be called with a turbofish; omitting it is a compile error at
///   the call site, which is the intent;
/// - `passive = [i, ...]` — the listed edge positions are **passive** (read
///   but not activating; sample's data edge is `passive = [0]`). Becomes the
///   `__WF_OP_<NAME>_PASSIVE` bitmask const the emission folds into dispatch
///   conditions;
/// - `init_arg` — the **seeded-accumulator** shape (fold): the call site's
///   single plain argument is the initial `State`, cloned into both the
///   state and the value slot (so passive reads before the first tick see
///   the seed), and the op's `Cfg` is a literal closure passed by value. The
///   generated `Builder` method takes that seed as an `init` parameter ahead
///   of the config — `fold(src, init, f)`;
/// - `alias = name` (or `alias = [a, b]`) — also emit the `nitro!` forwarders
///   under these names, so a compiled graph can spell the op by its fluent
///   method when that differs from `build` (`kill_switch` → `switch_op`). The
///   `Builder` method keeps the `build` name; only dispatch is aliased. A face
///   that passes the same edges in another order names it —
///   `alias = fix_bridge_sending(1, 0)`, the build edge at each call position.
struct OpArgs {
    build: Ident,
    no_builder: bool,
    init_arg: bool,
    fluent: bool,
    passive: u32,
    /// Impl type parameters the **call site** supplies by turbofish, because
    /// nothing in the op's `Cfg` / `In` / `Out` mentions them and inference
    /// therefore cannot reach them.
    ///
    /// The latency stamps are the motivating case: `Stamp<P, S>` names its
    /// stage `S` only in a `PhantomData`, so `.stamp::<quote::produce>()`
    /// carries it as a *type*, and the `nitro!` value-dispatch table has no
    /// value to forward. Listing `S` here hoists it to the **front** of every
    /// generated forwarder's parameter list, so the emission can prefix the
    /// call-site turbofish and let rustc infer the rest positionally.
    ///
    /// Order matters and is the declaration order given here.
    explicit: Vec<Ident>,
    /// Further method names the op's forwarders are emitted under, so
    /// `nitro!` can dispatch the op by its **fluent** spelling when that is
    /// not its `build` name — `kill_switch` for `switch_op`. Only an alias
    /// whose fluent method takes the op's edges and `Cfg` fields in the
    /// `build` order is honest: the macro forwards call-site arguments
    /// positionally, so a face that reorders them needs a composite instead.
    ///
    /// An alias may carry an edge **order** — `fix_bridge_sending(1, 0)` —
    /// for a face that takes the same edges in a different order: entry `k`
    /// is the build edge the fluent call passes at position `k` (receiver
    /// first). Its forwarders take the pairs in that order and shuffle them
    /// back, so `nitro!` can still forward call-site edges positionally.
    alias: Vec<(Ident, Option<Vec<usize>>)>,
}

impl Parse for OpArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let key: Ident = input.parse()?;
        if key != "build" {
            return Err(syn::Error::new(
                key.span(),
                "expected `build = <method name>`",
            ));
        }
        input.parse::<Token![=]>()?;
        let build: Ident = input.parse()?;
        let mut no_builder = false;
        let mut init_arg = false;
        let mut fluent = false;
        let mut passive: u32 = 0;
        let mut explicit: Vec<Ident> = Vec::new();
        let mut alias: Vec<(Ident, Option<Vec<usize>>)> = Vec::new();
        while input.peek(Token![,]) {
            input.parse::<Token![,]>()?;
            let flag: Ident = input.parse()?;
            match flag.to_string().as_str() {
                "no_builder" => no_builder = true,
                "init_arg" => init_arg = true,
                "fluent" => fluent = true,
                // `explicit = S` / `explicit = [S, T]` — impl type params the
                // call site supplies by turbofish. See `OpArgs::explicit`.
                "explicit" => {
                    input.parse::<Token![=]>()?;
                    if input.peek(syn::token::Bracket) {
                        let content;
                        syn::bracketed!(content in input);
                        for id in content.parse_terminated(Ident::parse, Token![,])? {
                            explicit.push(id);
                        }
                    } else {
                        explicit.push(input.parse()?);
                    }
                }
                // `alias = kill_switch` / `alias = [a, b]` — further names the
                // forwarders answer to. See `OpArgs::alias`.
                "alias" => {
                    input.parse::<Token![=]>()?;
                    // One alias: a name, then optionally its edge order.
                    fn one(input: ParseStream) -> syn::Result<(Ident, Option<Vec<usize>>)> {
                        let name: Ident = input.parse()?;
                        if !input.peek(syn::token::Paren) {
                            return Ok((name, None));
                        }
                        let content;
                        syn::parenthesized!(content in input);
                        let order = content
                            .parse_terminated(syn::LitInt::parse, Token![,])?
                            .iter()
                            .map(|lit| lit.base10_parse::<usize>())
                            .collect::<syn::Result<_>>()?;
                        Ok((name, Some(order)))
                    }
                    let names: Vec<(Ident, Option<Vec<usize>>)> = if input.peek(syn::token::Bracket)
                    {
                        let content;
                        syn::bracketed!(content in input);
                        content
                            .parse_terminated(one, Token![,])?
                            .into_iter()
                            .collect()
                    } else {
                        vec![one(input)?]
                    };
                    for (name, order) in names {
                        if name == build || alias.iter().any(|(a, _)| *a == name) {
                            return Err(syn::Error::new(
                                name.span(),
                                format!("`alias = {name}` repeats a name this op already has"),
                            ));
                        }
                        alias.push((name, order));
                    }
                }
                "passive" => {
                    input.parse::<Token![=]>()?;
                    let content;
                    syn::bracketed!(content in input);
                    for lit in content.parse_terminated(syn::LitInt::parse, Token![,])? {
                        let pos: u32 = lit.base10_parse()?;
                        if pos >= 32 {
                            return Err(syn::Error::new(
                                lit.span(),
                                "passive edge positions must be < 32",
                            ));
                        }
                        passive |= 1 << pos;
                    }
                }
                other => {
                    return Err(syn::Error::new(
                        flag.span(),
                        format!(
                            "unknown #[op] flag `{other}`; expected `no_builder`, \
                             `init_arg`, `fluent`, `explicit = [..]`, \
                             `alias = [..]`, or `passive = [..]`"
                        ),
                    ));
                }
            }
        }
        Ok(OpArgs {
            build,
            no_builder,
            init_arg,
            fluent,
            passive,
            explicit,
            alias,
        })
    }
}

/// True for the unit type `()` — a `Cfg = ()` op takes no config argument.
fn is_unit_type(ty: &Type) -> bool {
    matches!(ty, Type::Tuple(t) if t.elems.is_empty())
}

fn is_bool(ty: &Type) -> bool {
    matches!(ty, Type::Path(p) if p.path.is_ident("bool"))
}

/// Strip lifetimes from a type (`&'a T` -> `&T`), recursively — forwarder
/// signatures use elided lifetimes where `Op::In<'a>` names one.
fn strip_lifetimes(ty: &Type) -> Type {
    let mut ty = ty.clone();
    strip_lifetimes_mut(&mut ty);
    ty
}

fn strip_lifetimes_mut(ty: &mut Type) {
    match ty {
        Type::Reference(r) => {
            r.lifetime = None;
            strip_lifetimes_mut(&mut r.elem);
        }
        Type::Tuple(t) => t.elems.iter_mut().for_each(strip_lifetimes_mut),
        Type::Path(p) => {
            for seg in p.path.segments.iter_mut() {
                if let syn::PathArguments::AngleBracketed(args) = &mut seg.arguments {
                    for arg in args.args.iter_mut() {
                        if let syn::GenericArgument::Type(t) = arg {
                            strip_lifetimes_mut(t);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

/// The identifiers appearing anywhere in a token stream — used to filter an
/// impl's generic params down to those a given type actually mentions.
fn idents_in(tokens: TokenStream2, out: &mut std::collections::HashSet<String>) {
    for tt in tokens {
        match tt {
            proc_macro2::TokenTree::Ident(i) => {
                out.insert(i.to_string());
            }
            proc_macro2::TokenTree::Group(g) => idents_in(g.stream(), out),
            _ => {}
        }
    }
}

fn idents_of(tokens: TokenStream2) -> std::collections::HashSet<String> {
    let mut set = std::collections::HashSet::new();
    idents_in(tokens, &mut set);
    set
}

/// The parsed shape of an `Op::In` tuple: its stream edges, and how to build
/// the op's `In` value from the **uniform pairs input** the `nitro!` emission
/// always passes — `((&v0, t0), (&v1, t1), ...)`, one `(value, tick)` pair
/// per edge. Element forms:
/// - `&T` — edge, value only;
/// - `(&T, bool)` — edge with its tick flag;
/// - bare `bool` — the tick flag of the *previous* edge (delay's flat form).
struct InShape {
    /// Per-edge value reference types, lifetimes stripped (`&T`).
    edge_ref_tys: Vec<Type>,
    /// Per-edge value types (`T`), for `'static` predicates.
    edge_val_tys: Vec<Type>,
    /// Per edge: does the op's `In` actually read that edge's tick flag? The
    /// interpreted builder only reads the engine's tick vector for edges
    /// where it does (every other edge's flag is a constant `false` the op
    /// never looks at).
    edge_uses_tick: Vec<bool>,
    /// Builds the op's `In` from the pairs param `__input`.
    in_expr: TokenStream2,
}

fn parse_in_shape(in_ty: &Type) -> syn::Result<InShape> {
    let Type::Tuple(tup) = in_ty else {
        return Err(syn::Error::new(
            in_ty.span(),
            "#[op]: `type In<'a>` must be a tuple (possibly empty for sources)",
        ));
    };
    let mut edge_ref_tys = Vec::new();
    let mut edge_val_tys = Vec::new();
    let mut edge_uses_tick: Vec<bool> = Vec::new();
    let mut elems: Vec<TokenStream2> = Vec::new();
    for elem in &tup.elems {
        match elem {
            Type::Reference(r) => {
                let ix = syn::Index::from(edge_ref_tys.len());
                edge_ref_tys.push(strip_lifetimes(elem));
                edge_val_tys.push(strip_lifetimes(&r.elem));
                edge_uses_tick.push(false);
                elems.push(quote! { __input.#ix.0 });
            }
            Type::Tuple(pair)
                if pair.elems.len() == 2
                    && matches!(pair.elems[0], Type::Reference(_))
                    && is_bool(&pair.elems[1]) =>
            {
                let ix = syn::Index::from(edge_ref_tys.len());
                let Type::Reference(r) = &pair.elems[0] else {
                    unreachable!("guarded by the match arm");
                };
                edge_ref_tys.push(strip_lifetimes(&pair.elems[0]));
                edge_val_tys.push(strip_lifetimes(&r.elem));
                edge_uses_tick.push(true);
                elems.push(quote! { (__input.#ix.0, __input.#ix.1) });
            }
            other if is_bool(other) => {
                if edge_ref_tys.is_empty() {
                    return Err(syn::Error::new(
                        other.span(),
                        "#[op]: a bare `bool` In element must follow the edge it is the tick of",
                    ));
                }
                let last = edge_ref_tys.len() - 1;
                edge_uses_tick[last] = true;
                let ix = syn::Index::from(last);
                elems.push(quote! { __input.#ix.1 });
            }
            other => {
                return Err(syn::Error::new(
                    other.span(),
                    "#[op]: In elements must be `&T` (edge), `(&T, bool)` (edge + tick), or \
                     `bool` (previous edge\'s tick)",
                ));
            }
        }
    }
    let in_expr = if tup.elems.is_empty() {
        quote! { () }
    } else {
        quote! { ( #(#elems,)* ) }
    };
    Ok(InShape {
        edge_ref_tys,
        edge_val_tys,
        edge_uses_tick,
        in_expr,
    })
}

fn expand_op(args: &OpArgs, imp: &ItemImpl) -> syn::Result<TokenStream2> {
    let self_ty = &*imp.self_ty;

    // Pull `In` / `Cfg` / `State` / `Out` off the impl\'s associated types,
    // the `ACTIVATION` expression off its associated const, and whether the
    // impl overrides `start`.
    let (mut in_ty, mut cfg_ty, mut state_ty, mut out_ty) = (None, None, None, None);
    let mut activation_expr: Option<Expr> = None;
    let mut overrides_start = false;
    let (mut overrides_stop, mut overrides_teardown) = (false, false);
    for it in &imp.items {
        match it {
            ImplItem::Type(t) => match t.ident.to_string().as_str() {
                "In" => in_ty = Some(t.ty.clone()),
                "Cfg" => cfg_ty = Some(t.ty.clone()),
                "State" => state_ty = Some(t.ty.clone()),
                "Out" => out_ty = Some(t.ty.clone()),
                _ => {}
            },
            ImplItem::Const(c) if c.ident == "ACTIVATION" => {
                activation_expr = Some(c.expr.clone());
            }
            ImplItem::Fn(f) => match f.sig.ident.to_string().as_str() {
                "start" => overrides_start = true,
                "stop" => overrides_stop = true,
                "teardown" => overrides_teardown = true,
                _ => {}
            },
            _ => {}
        }
    }
    let missing =
        |what: &str| syn::Error::new(imp.span(), format!("#[op]: impl has no `type {what}`"));
    let in_ty = in_ty.ok_or_else(|| missing("In"))?;
    let cfg_ty = cfg_ty.ok_or_else(|| missing("Cfg"))?;
    let state_ty = state_ty.ok_or_else(|| missing("State"))?;
    let out_ty = out_ty.ok_or_else(|| missing("Out"))?;
    let shape = parse_in_shape(&in_ty)?;
    let edge_count = shape.edge_ref_tys.len();
    if args
        .passive
        .checked_shr(edge_count as u32)
        .unwrap_or_default()
        != 0
    {
        return Err(syn::Error::new(
            self_ty.span(),
            format!("#[op]: `passive` names an edge position beyond this op's {edge_count} inputs"),
        ));
    }
    let activation_expr = activation_expr
        .ok_or_else(|| syn::Error::new(imp.span(), "#[op]: impl has no `const ACTIVATION`"))?;

    // Emit the impl\'s generic *parameters* bare (`<A, B, F>`) and route every
    // bound — inline ones and the impl\'s own `where` — into a single `where`
    // clause, so a param is never bounded in two places
    // (`multiple_bound_locations`). Add the preds the slot machinery needs:
    // indexable edge values (`'static`) and a default-able output slot.
    let mut bare_params: Vec<TokenStream2> = Vec::new();
    let mut param_names: Vec<String> = Vec::new();
    let mut type_params: Vec<Ident> = Vec::new();
    let mut inline_bounds: Vec<(String, TokenStream2)> = Vec::new();
    let mut preds: Vec<TokenStream2> = Vec::new();
    for p in &imp.generics.params {
        match p {
            syn::GenericParam::Type(tp) => {
                let id = &tp.ident;
                bare_params.push(quote! { #id });
                param_names.push(id.to_string());
                type_params.push(id.clone());
                if !tp.bounds.is_empty() {
                    let bounds = &tp.bounds;
                    inline_bounds.push((id.to_string(), quote! { #id: #bounds }));
                    preds.push(quote! { #id: #bounds });
                }
            }
            other => bare_params.push(quote! { #other }),
        }
    }
    let mut where_preds_src: Vec<TokenStream2> = Vec::new();
    if let Some(w) = &imp.generics.where_clause {
        for pr in &w.predicates {
            where_preds_src.push(quote! { #pr });
            preds.push(quote! { #pr });
        }
    }
    for val_ty in &shape.edge_val_tys {
        preds.push(quote! { #val_ty: 'static });
    }
    // The forwarders always seed the value slot with `Default::default()`;
    // the generated `Builder` method does too *unless* `init_arg` seeds it
    // from the call site, so that predicate is added per consumer rather than
    // baked into the shared list (an `init_arg` accumulator need not be
    // `Default` — `fold` over a non-`Default` type stays legal fluently).
    let base_preds = preds.clone();
    preds.push(quote! { #out_ty: ::core::default::Default });

    // `explicit = [..]`: type parameters nothing in `Cfg`/`In`/`Out` mentions,
    // so inference cannot reach them. They are NOT passed as a turbofish on the
    // forwarder — Rust requires all of a function's type arguments or none, and
    // the `nitro!` emission cannot know how many the forwarder has (it only
    // ever sees a method-name token; never naming the op type is the whole
    // design). Instead the stage crosses as a **value**: each forwarder takes a
    // leading `PhantomData<S>` and the emission passes
    // `PhantomData::<the_stage>`, so inference resolves `S` from an argument
    // like every other parameter. Same deferral trick as `cycle_owned_cfg`
    // passing a literal closure by value.
    //
    // Validated against the impl's own params: a typo would otherwise surface
    // as a baffling inference failure at every call site.
    for e in &args.explicit {
        if !param_names.contains(&e.to_string()) {
            return Err(syn::Error::new(
                e.span(),
                format!(
                    "`explicit = {e}` names no type parameter of this impl (found: {})",
                    param_names.join(", ")
                ),
            ));
        }
    }
    // Prepended to every generated forwarder's parameter list.
    let stage_param: TokenStream2 = if args.explicit.is_empty() {
        quote! {}
    } else {
        let tys = &args.explicit;
        quote! { _stage: ::core::marker::PhantomData<(#(#tys,)*)>, }
    };
    // The erased no-op forwarders are generic over everything, so they take the
    // stage as an opaque param rather than naming it.
    let stage_param_erased: TokenStream2 = if args.explicit.is_empty() {
        quote! {}
    } else {
        quote! { _stage: __Stage, }
    };
    let stage_generic_erased: TokenStream2 = if args.explicit.is_empty() {
        quote! {}
    } else {
        quote! { __Stage, }
    };

    let generics = if bare_params.is_empty() {
        quote! {}
    } else {
        quote! { <#(#bare_params),*> }
    };
    let where_tokens = quote! { where #(#preds),* };

    // ---- nitro! forwarders --------------------------------------------------
    //
    // Generic functions the `nitro!` emission calls by naming convention
    // (`__wf_op_<name>_cycle` ...), so the macro never names the op type —
    // rustc\'s inference resolves it from the argument types at the expansion
    // site. The emission is uniform: every edge arrives as a `(value, tick)`
    // pair; `in_expr` adapts the pairs to the op\'s declared `In` shape. The
    // `_owned` variants take the (literal-closure) `Cfg` by value as a direct
    // argument for the same inference deferral as `cycle_owned_cfg`.
    let forwarders_for = |(name, order): (&Ident, Option<&[usize]>)| -> TokenStream2 {
        let cycle_fn = format_ident!("__wf_op_{}_cycle", name);
        let cycle_owned_fn = format_ident!("__wf_op_{}_cycle_owned", name);
        let start_fn = format_ident!("__wf_op_{}_start", name);
        let start_owned_fn = format_ident!("__wf_op_{}_start_owned", name);
        let stop_fn = format_ident!("__wf_op_{}_stop", name);
        let stop_owned_fn = format_ident!("__wf_op_{}_stop_owned", name);
        let teardown_fn = format_ident!("__wf_op_{}_teardown", name);
        let teardown_owned_fn = format_ident!("__wf_op_{}_teardown_owned", name);
        let seed_state_fn = format_ident!("__wf_op_{}_seed_state", name);
        let seed_value_fn = format_ident!("__wf_op_{}_seed_value", name);
        let upper = name.to_string().to_uppercase();
        let activation_const = format_ident!("__WF_OP_{}_ACTIVATION", upper);
        let passive_const = format_ident!("__WF_OP_{}_PASSIVE", upper);
        // An alias with an edge `order` takes its pairs in the *fluent* call
        // order — `order[k]` is the build edge at call position `k` — and
        // shuffles them back to the build order before the op's `In` is
        // built, so everything below the shuffle is the build name's code.
        // The passive mask moves with the edges it describes.
        let identity: Vec<usize> = (0..shape.edge_ref_tys.len()).collect();
        let order = order.unwrap_or(&identity);
        let passive_mask = order
            .iter()
            .enumerate()
            .filter(|(_, build)| args.passive & (1 << **build) != 0)
            .fold(0u32, |mask, (k, _)| mask | (1 << k));

        let edge_ref_tys: Vec<&Type> = order.iter().map(|&j| &shape.edge_ref_tys[j]).collect();
        let pairs_ty = if edge_ref_tys.is_empty() {
            quote! { () }
        } else {
            quote! { ( #((#edge_ref_tys, bool),)* ) }
        };
        let in_expr = if *order == identity[..] {
            shape.in_expr.clone()
        } else {
            let build_in = &shape.in_expr;
            let at: Vec<syn::Index> = (0..order.len())
                .map(|j| {
                    let k = order
                        .iter()
                        .position(|&b| b == j)
                        .expect("validated permutation");
                    syn::Index::from(k)
                })
                .collect();
            quote! { { let __input = ( #(__input.#at,)* ); #build_in } }
        };

        // Seed forwarders are *structural*: they return the State/Out type
        // written in the impl, generic only over the params those tokens mention
        // (plus the ignored cfg param `P`). Anything more would leave dangling
        // inference vars at the call site. The default is `Default::default()`;
        // ops needing config-derived seeds (fold) hand-write these forwarders.
        let seed_fn = |ret_ty: &Type, fn_name: &Ident| {
            let ret_idents = idents_of(quote! { #ret_ty });
            let kept: Vec<Ident> = param_names
                .iter()
                .filter(|p| ret_idents.contains(*p))
                .map(|p| format_ident!("{}", p))
                .collect();
            let kept_names: std::collections::HashSet<String> =
                kept.iter().map(|i| i.to_string()).collect();
            // A bound predicate is kept only if every impl generic it mentions
            // is kept — else it would drag in dangling params.
            let mut seed_preds: Vec<TokenStream2> = Vec::new();
            for (owner, bound) in &inline_bounds {
                if kept_names.contains(owner) {
                    let mentioned = idents_of(bound.clone());
                    if param_names
                        .iter()
                        .all(|p| !mentioned.contains(p) || kept_names.contains(p))
                    {
                        seed_preds.push(bound.clone());
                    }
                }
            }
            for pr in &where_preds_src {
                let mentioned = idents_of(pr.clone());
                if param_names.iter().any(|p| mentioned.contains(p))
                    && param_names
                        .iter()
                        .all(|p| !mentioned.contains(p) || kept_names.contains(p))
                {
                    seed_preds.push(pr.clone());
                }
            }
            seed_preds.push(quote! { #ret_ty: ::core::default::Default });
            quote! {
                #[doc(hidden)]
                #[inline(always)]
                #[allow(clippy::unused_unit)]
                pub fn #fn_name <#(#kept,)* __P> (_cfg: &__P) -> #ret_ty
                where #(#seed_preds),*
                {
                    ::core::default::Default::default()
                }
            }
        };
        let (seed_state, seed_value) = if args.init_arg {
            // Seeded-accumulator shape: the call site's plain argument is the
            // initial `State`, cloned into the state *and* the value slot (so a
            // passive read before the first tick sees the seed — fold's legacy
            // parity). Generic only over the params the State/Out tokens
            // mention, like the Default-based seeds.
            let seed = |ret_ty: &Type, fn_name: &Ident| {
                let mentioned = {
                    let mut set = idents_of(quote! { #state_ty });
                    set.extend(idents_of(quote! { #ret_ty }));
                    set
                };
                let kept: Vec<Ident> = param_names
                    .iter()
                    .filter(|p| mentioned.contains(*p))
                    .map(|p| format_ident!("{}", p))
                    .collect();
                let kept_names: std::collections::HashSet<String> =
                    kept.iter().map(|i| i.to_string()).collect();
                let mut seed_preds: Vec<TokenStream2> = Vec::new();
                for (owner, bound) in &inline_bounds {
                    if kept_names.contains(owner) {
                        let bound_mentions = idents_of(bound.clone());
                        if param_names
                            .iter()
                            .all(|p| !bound_mentions.contains(p) || kept_names.contains(p))
                        {
                            seed_preds.push(bound.clone());
                        }
                    }
                }
                for pr in &where_preds_src {
                    let pr_mentions = idents_of(pr.clone());
                    if param_names.iter().any(|p| pr_mentions.contains(p))
                        && param_names
                            .iter()
                            .all(|p| !pr_mentions.contains(p) || kept_names.contains(p))
                    {
                        seed_preds.push(pr.clone());
                    }
                }
                seed_preds.push(quote! { #state_ty: ::core::clone::Clone });
                let kept_list = if kept.is_empty() {
                    quote! {}
                } else {
                    quote! { <#(#kept),*> }
                };
                quote! {
                    #[doc(hidden)]
                    #[inline(always)]
                    pub fn #fn_name #kept_list (__init: &#state_ty) -> #ret_ty
                    where #(#seed_preds),*
                    {
                        ::core::clone::Clone::clone(__init)
                    }
                }
            };
            (
                seed(&state_ty, &seed_state_fn),
                seed(&out_ty, &seed_value_fn),
            )
        } else {
            (
                seed_fn(&state_ty, &seed_state_fn),
                seed_fn(&out_ty, &seed_value_fn),
            )
        };

        // `_start_owned` is called when the op\'s config is a literal closure: the
        // closure cannot be re-created for the start call (its duplicate would
        // have un-inferable parameter types), so the convention is that
        // closure-config ops have no config-touching start hook. When the impl
        // does not override `start`, that is a plain no-op, fully generic so no
        // op params dangle. An op that overrides `start` *and* has a closure
        // config must hand-write its forwarders (this fn is then not emitted, so
        // the call site fails to resolve rather than silently skipping the hook).
        let start_owned = if overrides_start {
            quote! {}
        } else {
            quote! {
                #[doc(hidden)]
                #[inline(always)]
                pub fn #start_owned_fn <#stage_generic_erased __Plain, __State> (
                    #stage_param_erased
                    _plain: &mut __Plain,
                    _state: &mut __State,
                    _ctx: &mut ::wingfoil::op::Ctx<'_>,
                ) -> ::anyhow::Result<()> {
                    ::core::result::Result::Ok(())
                }
            }
        };

        // `_start`, same principle as the seeds: when the impl does not override
        // `start` the forwarder is a fully-erased no-op — a real forwarding fn
        // would carry op generics that `Cfg`/`State` may not mention (filter's
        // `T`), leaving un-inferable type vars at the call site. When `start`
        // *is* overridden the real forwarder is emitted with the op's generics;
        // such ops (ticker, constant) anchor them through `Cfg`/`State`.
        let start = if overrides_start {
            quote! {
                #[doc(hidden)]
                #[inline(always)]
                pub fn #start_fn #generics (
                    #stage_param
                    __cfg: &mut #cfg_ty,
                    __state: &mut #state_ty,
                    __ctx: &mut ::wingfoil::op::Ctx<'_>,
                ) -> ::anyhow::Result<()>
                #where_tokens
                {
                    <#self_ty as ::wingfoil::op::Op>::start(__cfg, __state, __ctx)
                }
            }
        } else {
            quote! {
                #[doc(hidden)]
                #[inline(always)]
                pub fn #start_fn <#stage_generic_erased __Cfg, __State> (
                    #stage_param_erased
                    _cfg: &mut __Cfg,
                    _state: &mut __State,
                    _ctx: &mut ::wingfoil::op::Ctx<'_>,
                ) -> ::anyhow::Result<()> {
                    ::core::result::Result::Ok(())
                }
            }
        };

        // `_cycle_owned`'s plain slot is unused `()` normally; under `init_arg`
        // it is the accumulator seed (typed `State`), which the cycle ignores —
        // the seeds consumed it at declaration time. `_cycle` (hoisted non-closure
        // config) is not emitted under `init_arg`: that shape would need a
        // `(init, cfg)` tuple whose seeding one signature cannot express — a
        // seeded op's config must be a literal closure (hand-write otherwise).
        let owned_plain_ty = if args.init_arg {
            quote! { #state_ty }
        } else {
            quote! { () }
        };
        let cycle_owned = quote! {
            #[doc(hidden)]
            #[inline(always)]
            pub fn #cycle_owned_fn #generics (
                #stage_param
                mut __cfg: #cfg_ty,
                __plain: &mut #owned_plain_ty,
                __state: &mut #state_ty,
                __input: #pairs_ty,
                __ctx: &mut ::wingfoil::op::Ctx<'_>,
            ) -> ::anyhow::Result<::wingfoil::op::Tick<#out_ty>>
            #where_tokens
            {
                <#self_ty as ::wingfoil::op::Op>::cycle(&mut __cfg, __state, #in_expr, __ctx)
            }
        };
        let cycle = if args.init_arg {
            quote! {}
        } else {
            quote! {
                #[doc(hidden)]
                #[inline(always)]
                pub fn #cycle_fn #generics (
                    #stage_param
                    __cfg: &mut #cfg_ty,
                    __state: &mut #state_ty,
                    __input: #pairs_ty,
                    __ctx: &mut ::wingfoil::op::Ctx<'_>,
                ) -> ::anyhow::Result<::wingfoil::op::Tick<#out_ty>>
                #where_tokens
                {
                    <#self_ty as ::wingfoil::op::Op>::cycle(__cfg, __state, #in_expr, __ctx)
                }
            }
        };

        // `_stop` / `_teardown` — the end-of-run lifecycle hooks. Emitted for
        // *every* op and always *real* (calling `<X as Op>::stop`/`teardown`,
        // whose trait default is a no-op that constant-folds away): the `nitro!`
        // tail can then call them for every node unconditionally without the macro
        // knowing which ops override a hook. Crucially they mirror
        // `cycle` / `cycle_owned` *exactly* — same `#pairs_ty` input parameter,
        // ignored by the hook — so rustc anchors the op's generics (and, in the
        // `_owned` variant, a literal-closure config's argument types) from the
        // call-site input the same way `cycle` does. A fully-erased no-op could
        // not: a bare closure literal handed to a signature that never relates it
        // to a typed input fails inference (E0282). The `_owned` variant threads
        // the closure through by value so a `finally` closure reaches its
        // `teardown`.
        let lifecycle = |plain_fn: &Ident, owned_fn: &Ident, hook: &Ident| {
            quote! {
                #[doc(hidden)]
                #[inline(always)]
                pub fn #plain_fn #generics (
                    #stage_param
                    __cfg: &mut #cfg_ty,
                    __state: &mut #state_ty,
                    __input: #pairs_ty,
                    __ctx: &mut ::wingfoil::op::Ctx<'_>,
                ) -> ::anyhow::Result<()>
                #where_tokens
                {
                    let _ = __input;
                    <#self_ty as ::wingfoil::op::Op>::#hook(__cfg, __state, __ctx)
                }

                #[doc(hidden)]
                #[inline(always)]
                pub fn #owned_fn #generics (
                    #stage_param
                    mut __cfg: #cfg_ty,
                    __plain: &mut #owned_plain_ty,
                    __state: &mut #state_ty,
                    __input: #pairs_ty,
                    __ctx: &mut ::wingfoil::op::Ctx<'_>,
                ) -> ::anyhow::Result<()>
                #where_tokens
                {
                    let _ = (__plain, __input);
                    <#self_ty as ::wingfoil::op::Op>::#hook(&mut __cfg, __state, __ctx)
                }
            }
        };
        let stop = lifecycle(&stop_fn, &stop_owned_fn, &format_ident!("stop"));
        let teardown = lifecycle(&teardown_fn, &teardown_owned_fn, &format_ident!("teardown"));

        quote! {
            #[doc(hidden)]
            pub const #activation_const: ::wingfoil::op::Activation = #activation_expr;
            /// Bit i set = edge i is passive (does not activate the node).
            #[doc(hidden)]
            pub const #passive_const: u32 = #passive_mask;

            #cycle

            #cycle_owned

            #start
            #start_owned
            #stop
            #teardown
            #seed_state
            #seed_value
        }
    };
    // One forwarder family per name the op answers to: its `build` name, and
    // every `alias` — the fluent spelling, when it differs, so a `nitro!`
    // block can write the method the fluent face is called by.
    for (alias, order) in &args.alias {
        if let Some(order) = order {
            let mut seen = vec![false; edge_count];
            let valid = order.len() == edge_count
                && order
                    .iter()
                    .all(|&j| j < edge_count && !std::mem::replace(&mut seen[j], true));
            if !valid {
                return Err(syn::Error::new(
                    alias.span(),
                    format!(
                        "`alias = {alias}(..)` must list each of this op's {edge_count} edge \
                         positions exactly once, in the fluent call's order"
                    ),
                ));
            }
        }
    }
    let forwarders: TokenStream2 = std::iter::once((&args.build, None))
        .chain(args.alias.iter().map(|(n, o)| (n, o.as_deref())))
        .map(forwarders_for)
        .collect();

    // ---- interpreted Builder method, and the fluent method over it ---------
    let bshape = BuilderShape {
        self_ty,
        type_params: &type_params,
        shape: &shape,
        cfg_ty: &cfg_ty,
        state_ty: &state_ty,
        out_ty: &out_ty,
        generics: &generics,
        preds: &base_preds,
        overrides_start,
        overrides_stop,
        overrides_teardown,
    };
    if args.fluent && args.no_builder {
        return Err(syn::Error::new(
            args.build.span(),
            "#[op]: `fluent` needs the generated `Builder` method it forwards to — \
             remove `no_builder`, or write the fluent method by hand",
        ));
    }
    let builder = if args.no_builder {
        quote! {}
    } else {
        expand_builder(args, &bshape)?
    };
    let fluent = if args.fluent {
        expand_fluent(args, &bshape)?
    } else {
        quote! {}
    };

    Ok(quote! {
        #forwarders
        #builder
        #fluent
    })
}

/// What [`expand_builder`] needs from the `#[op]` impl to write the op's
/// interpreted `Builder` method.
struct BuilderShape<'a> {
    self_ty: &'a Type,
    /// The impl's type parameters, in declaration order (`[A, B, F]`).
    type_params: &'a [Ident],
    shape: &'a InShape,
    cfg_ty: &'a Type,
    state_ty: &'a Type,
    out_ty: &'a Type,
    /// The impl's generic parameters, bare (`<A, B, F>`).
    generics: &'a TokenStream2,
    /// The impl's own bounds, routed into one `where` list. Does **not**
    /// include the `Out: Default` the forwarders add — see `base_preds`.
    preds: &'a [TokenStream2],
    overrides_start: bool,
    overrides_stop: bool,
    overrides_teardown: bool,
}

/// Generate the op's interpreted `Builder` method — the wiring the engine
/// would otherwise carry by hand, once per op.
///
/// This covers **every** `In` shape [`parse_in_shape`] accepts: zero or more
/// edges, each read by value (`&T`) or with its tick flag (`(&T, bool)`, or a
/// trailing bare `bool`), any per-edge `passive` mask, the op's `start` /
/// `stop` / `teardown` hooks, and either a `Default`-seeded state or an
/// `init_arg` seed taken from the call site. The emitted body is exactly the
/// sequence the `#[op]` wiring seam on `Builder` exposes
/// (`next_node_index` → `slot`/`new_slot` → `push_node` → the `set_*`
/// attachers), so a hand-written builder and a generated one are the same
/// code; the remaining hand-written ones exist because their *signature*
/// differs from the op's shape (`bimap`/`trimap` take runtime active/passive
/// flags; `with_time` seeds its slot from the input rather than `Default`),
/// not because the shape is out of reach.
///
/// # The method arrives on an **extension trait**, not an inherent `impl`
///
/// The method is declared on a generated, per-op trait
/// (`__WfBuild<CamelName>`) and implemented for `::wingfoil::interp::Builder`.
/// An inherent `impl` on a type the expanding crate does not own is not
/// expressible, so the inherent form pinned `#[op]` to `wingfoil` itself —
/// which is [#782](https://github.com/wingfoil-io/wingfoil/issues/782), the
/// last gap between authoring a *user* op and authoring a *built-in* one. A
/// local trait implemented for a foreign type is coherent from any crate, so
/// the same attribute now expands identically in either position.
///
/// The price is ordinary trait scoping: the generated method is callable only
/// where its trait is in scope. In the op's own module that is automatic; from
/// another module, `use path::to::__WfBuild<CamelName>;`. In-crate that is why
/// `fluent.rs` and `adapters::statistics` glob-import the catalog
/// modules that define the ops they wire.
fn expand_builder(args: &OpArgs, b: &BuilderShape<'_>) -> syn::Result<TokenStream2> {
    let (self_ty, shape) = (b.self_ty, b.shape);
    let (cfg_ty, state_ty, out_ty) = (b.cfg_ty, b.state_ty, b.out_ty);
    let (generics, name) = (b.generics, &args.build);
    let n = shape.edge_ref_tys.len();
    if n > 26 {
        return Err(syn::Error::new(
            self_ty.span(),
            "#[op]: a generated Builder method supports at most 26 input edges",
        ));
    }

    // One parameter per edge, in `In` order — `src` when there is only one
    // (reading `map(src, f)`), else `a`, `b`, `c`, … (reading `join(a, b, f)`).
    let edge_names: Vec<Ident> = (0..n)
        .map(|i| {
            if n == 1 {
                format_ident!("src")
            } else {
                format_ident!("{}", char::from(b'a' + i as u8))
            }
        })
        .collect();
    let slot_ids: Vec<Ident> = (0..n).map(|i| format_ident!("__slot{i}")).collect();
    let up_ids: Vec<Ident> = (0..n).map(|i| format_ident!("__up{i}")).collect();
    let borrow_ids: Vec<Ident> = (0..n).map(|i| format_ident!("__val{i}")).collect();
    let edge_params = edge_names
        .iter()
        .zip(&shape.edge_val_tys)
        .map(|(nm, ty)| quote! { #nm: ::wingfoil::interp::Handle<#ty> });

    // Active vs passive edges: an active edge triggers the node when it ticks
    // (it goes into `push_node`'s upstream list); a passive one is read but
    // recorded separately, only so `build()` can raise this node's dispatch
    // layer above the value it reads.
    let (mut active, mut passive) = (Vec::new(), Vec::new());
    for (i, up) in up_ids.iter().enumerate() {
        if args.passive & (1 << i) == 0 {
            active.push(up);
        } else {
            passive.push(up);
        }
    }
    let passive_stmt = if passive.is_empty() {
        quote! {}
    } else {
        quote! { self.set_passive_ups(__idx, ::std::vec![#(#passive),*]); }
    };

    // Only edges whose `In` shape reads a tick flag cost a lookup in the
    // engine's tick vector; the rest are handed a constant `false` the op
    // never reads.
    let uses_ticks = shape.edge_uses_tick.iter().any(|t| *t);
    let ticked_let = if uses_ticks {
        quote! { let __ticked = self.ticked_flags(); }
    } else {
        quote! {}
    };
    let tick_lets = shape
        .edge_uses_tick
        .iter()
        .enumerate()
        .filter(|(_, used)| **used)
        .map(|(i, _)| {
            let (t, up) = (format_ident!("__tick{i}"), &up_ids[i]);
            quote! { let #t = __ticked.borrow()[#up]; }
        });
    let tick_exprs: Vec<TokenStream2> = shape
        .edge_uses_tick
        .iter()
        .enumerate()
        .map(|(i, used)| {
            if *used {
                let t = format_ident!("__tick{i}");
                quote! { #t }
            } else {
                quote! { false }
            }
        })
        .collect();

    // The call into the op, with every edge's slot borrowed for exactly the
    // duration of the call: the borrows end with the block, before the tick's
    // value is written back to the output slot.
    let in_expr = &shape.in_expr;
    let cycle_call = if n == 0 {
        quote! { <#self_ty as ::wingfoil::op::Op>::cycle(__cfg, __state, (), &mut __ctx)? }
    } else {
        quote! {{
            #(let #borrow_ids = #slot_ids.borrow();)*
            let __input = ( #((&*#borrow_ids, #tick_exprs),)* );
            <#self_ty as ::wingfoil::op::Op>::cycle(__cfg, __state, #in_expr, &mut __ctx)?
        }}
    };

    // `Cfg = ()` ops take no config argument; an `init_arg` op takes its
    // accumulator seed ahead of the config, matching `fold(src, init, f)`.
    let has_cfg = !is_unit_type(cfg_ty);
    let cfg_param = if has_cfg {
        quote! { cfg: #cfg_ty, }
    } else {
        quote! {}
    };
    let cfg_arg = if has_cfg {
        quote! { cfg }
    } else {
        quote! { () }
    };
    let (init_param, state_seed, out_seed, reset_init) = if args.init_arg {
        (
            quote! { init: #state_ty, },
            quote! { ::core::clone::Clone::clone(&init) },
            quote! { ::core::clone::Clone::clone(&init) },
            quote! { let __init_reset = init; },
        )
    } else {
        (
            quote! {},
            quote! { <#state_ty as ::core::default::Default>::default() },
            quote! { <#out_ty as ::core::default::Default>::default() },
            quote! {},
        )
    };
    let (state_reseed, out_reseed) = if args.init_arg {
        (
            quote! { ::core::clone::Clone::clone(&__init_reset) },
            quote! { ::core::clone::Clone::clone(&__init_reset) },
        )
    } else {
        (
            quote! { <#state_ty as ::core::default::Default>::default() },
            quote! { <#out_ty as ::core::default::Default>::default() },
        )
    };

    // Lifecycle hooks: emitted only where the impl overrides one, so an op
    // without them pays nothing (`push_node`'s defaults are no-ops).
    let hook = |cell: &Ident, method: &Ident| {
        quote! {
            ::std::boxed::Box::new(move |__k| {
                let (__cfg, __state) = &mut *#cell.borrow_mut();
                let mut __ctx = ::wingfoil::op::Ctx::new(__k, __idx);
                <#self_ty as ::wingfoil::op::Op>::#method(__cfg, __state, &mut __ctx)
            })
        }
    };
    let (start_clone, start_hook) = if b.overrides_start {
        let cell = format_ident!("__cs_start");
        let body = hook(&cell, &format_ident!("start"));
        (quote! { let #cell = __cs.clone(); }, body)
    } else {
        (
            quote! {},
            quote! { ::std::boxed::Box::new(|_| ::core::result::Result::Ok(())) },
        )
    };
    let (stop_clone, stop_stmt) = if b.overrides_stop {
        let cell = format_ident!("__cs_stop");
        let body = hook(&cell, &format_ident!("stop"));
        (
            quote! { let #cell = __cs.clone(); },
            quote! { self.set_stop(#body); },
        )
    } else {
        (quote! {}, quote! {})
    };
    let (teardown_clone, teardown_stmt) = if b.overrides_teardown {
        let cell = format_ident!("__cs_teardown");
        let body = hook(&cell, &format_ident!("teardown"));
        (
            quote! { let #cell = __cs.clone(); },
            quote! { self.set_teardown(#body); },
        )
    } else {
        (quote! {}, quote! {})
    };

    let mut preds: Vec<TokenStream2> = b.preds.to_vec();
    preds.push(quote! { #cfg_ty: 'static });
    preds.push(quote! { #state_ty: 'static });
    preds.push(quote! { #out_ty: 'static });
    if args.init_arg {
        preds.push(quote! { #state_ty: ::core::clone::Clone });
    } else {
        preds.push(quote! { #state_ty: ::core::default::Default });
        preds.push(quote! { #out_ty: ::core::default::Default });
    }

    let doc = format!(
        "Interpreted-engine wiring for [`{name}`](Self::{name}). Generated by `#[op]` from \
         the op's `In` shape — one `Handle` parameter per input edge, then its config."
    );
    // The extension trait carrying the method. A *local* trait implemented for
    // the foreign `Builder` is coherent from any crate, which is what lets the
    // same attribute expand in a user's crate as well as in `wingfoil`.
    let trait_ident = format_ident!("__WfBuild{}", snake_to_pascal(&name.to_string()));
    let trait_doc = format!(
        "Extension trait carrying [`{name}`](Self::{name})'s interpreted wiring, generated \
         by `#[op]`. Implemented for `wingfoil::interp::Builder`; bring it into scope to call \
         `{name}` on a builder."
    );
    let method_sig = quote! {
        #name #generics (
            &mut self,
            #(#edge_params,)*
            #init_param
            #cfg_param
        ) -> ::wingfoil::interp::Handle<#out_ty>
        where #(#preds),*
    };
    Ok(quote! {
        #[doc = #trait_doc]
        #[doc(hidden)]
        pub trait #trait_ident {
            #[doc = #doc]
            #[allow(clippy::too_many_arguments)]
            fn #method_sig;
        }

        impl #trait_ident for ::wingfoil::interp::Builder {
            #[allow(clippy::too_many_arguments)]
            fn #method_sig
            {
                let __idx = self.next_node_index();
                #(let #up_ids = #edge_names.index();)*
                #(let #slot_ids = self.slot(#edge_names);)*
                let __out = self.new_slot::<#out_ty>(#out_seed);
                let __cs = ::std::rc::Rc::new(::core::cell::RefCell::new((
                    #cfg_arg,
                    #state_seed,
                )));
                #reset_init
                #ticked_let
                #start_clone
                #stop_clone
                #teardown_clone
                let __cs_cycle = __cs.clone();
                let __out_cycle = __out.clone();
                let (__cs_reset, __out_reset) = (__cs, __out);
                self.push_node(
                    ::std::vec![#(#active),*],
                    <#self_ty as ::wingfoil::op::Op>::ACTIVATION,
                    ::wingfoil::interp::short_type_name(::core::any::type_name::<#self_ty>()),
                    ::std::boxed::Box::new(move |__k| {
                        let (__cfg, __state) = &mut *__cs_cycle.borrow_mut();
                        let mut __ctx = ::wingfoil::op::Ctx::new(__k, __idx);
                        #(#tick_lets)*
                        let __tick = #cycle_call;
                        match __tick {
                            ::wingfoil::op::Tick::Value(__v) => {
                                *__out_cycle.borrow_mut() = __v;
                                ::core::result::Result::Ok(true)
                            }
                            ::wingfoil::op::Tick::Silent(__v) => {
                                *__out_cycle.borrow_mut() = __v;
                                ::core::result::Result::Ok(false)
                            }
                            ::wingfoil::op::Tick::Quiet => ::core::result::Result::Ok(false),
                        }
                    }),
                    #start_hook,
                );
                #stop_stmt
                #teardown_stmt
                #passive_stmt
                // A re-run restores the op's state and value slot to their
                // wiring-time values (see `ResetFn`).
                self.set_reset(::std::boxed::Box::new(move || {
                    __cs_reset.borrow_mut().1 = #state_reseed;
                    *__out_reset.borrow_mut() = #out_reseed;
                }));
                self.make_handle(__idx)
            }
        }
    })
}

/// Replace every occurrence of the identifier `from` with the tokens `to`,
/// recursively through groups — used to rewrite the op's first-edge type
/// parameter into the fluent macro's `$t` metavariable.
fn subst_ident(ts: TokenStream2, from: &Ident, to: &TokenStream2) -> TokenStream2 {
    ts.into_iter()
        .flat_map(|tt| match tt {
            proc_macro2::TokenTree::Ident(ref i) if i == from => {
                to.clone().into_iter().collect::<Vec<_>>()
            }
            proc_macro2::TokenTree::Group(g) => {
                vec![proc_macro2::TokenTree::Group(proc_macro2::Group::new(
                    g.delimiter(),
                    subst_ident(g.stream(), from, to),
                ))]
            }
            other => vec![other],
        })
        .collect()
}

/// Writes the op's **fluent method**, emitted as a `macro_rules!` that the
/// hand-written extension trait's `impl` block invokes.
///
/// The method itself is pure boilerplate over the generated `Builder` method:
/// the first input edge becomes `&self`, every later edge becomes a
/// `&Stream<_>` parameter whose handle is taken, and the op's config (plus an
/// `init_arg` seed) passes straight through — so the whole body is one
/// `self.wire(|b, h| b.<name>(h, ..))`.
///
/// Three receiver shapes are covered, and the op's own `In` decides which —
/// see [`FluentReceiver`]. The macro's invocation form is the tell: an op
/// whose first edge is a type parameter takes that type
/// (`__wf_fluent_map!(T);`), and the other two take nothing
/// (`__wf_fluent_rolling_mean!();`, `__wf_fluent_ticker!();`).
///
/// It is emitted as a `macro_rules!` rather than as an inherent method on
/// `Stream<T>` deliberately. An inherent impl would weld every op's method to
/// `Stream` itself, which is exactly the closed vocabulary the extension-trait
/// design exists to avoid; a macro is invoked from *whatever* trait impl the
/// op's author picks — `StreamOps` here, an adapter's own trait elsewhere.
/// That "whatever trait" now includes traits in *other crates*: `#[op]` is
/// re-exported as `wingfoil::op` and expands out-of-crate (#782), so this
/// macro's body is `::wingfoil::`-qualified rather than `$crate`-relative.
/// `$crate` would have been wrong the moment the attribute ran downstream — it
/// names the crate that *defines* the `macro_rules!`, which is the op author's.
/// The invoking `impl` needs the op's generated `__WfBuild<Name>` trait in
/// scope, like any other caller of a generated `Builder` method.
///
/// The trait **declaration** stays hand-written: it is the documented public
/// surface, and because rustc checks the generated body against it, a
/// signature that drifts from the op's shape is a compile error rather than a
/// silent mismatch.
///
/// That split is also why the combinators' `#[must_use]` (#830) lives on those
/// hand-written declarations and **not** in this quote. What this macro emits
/// lands inside a trait `impl`, and `#[must_use]` on a trait-impl method is
/// inert — rustc resolves a method call to the *trait's* item, so the attribute
/// there would never fire, and it warns `unused_attributes` ("cannot be used on
/// trait methods in impl blocks", a future hard error) into the bargain. So a
/// new transform or source gets the attribute written on its declaration in
/// `fluent.rs`; there is nothing this generator can do for it.
///
/// One shape stays hand-written by construction rather than oversight: an op
/// whose fluent signature orders its parameters differently from the generated
/// `(edges.., init, cfg)` — `delay_with_reset(delay, trigger)` — cannot be
/// expressed by a forwarder that follows the builder's order.
fn expand_fluent(args: &OpArgs, b: &BuilderShape<'_>) -> syn::Result<TokenStream2> {
    let (shape, name) = (b.shape, &args.build);
    let n = shape.edge_ref_tys.len();

    // Edge 0 is the receiver whenever the op has one, because the generated
    // body forwards through `Stream::wire`, which passes the receiver's handle
    // to the `Builder` method first.
    let receiver = if n == 0 {
        FluentReceiver::Source
    } else {
        let ty = &shape.edge_val_tys[0];
        let bare = match ty {
            Type::Path(p) => p
                .path
                .get_ident()
                .filter(|id| b.type_params.iter().any(|tp| tp == *id))
                .cloned(),
            _ => None,
        };
        match bare {
            Some(id) => FluentReceiver::Generic(id),
            // Concrete is *not* the fallback for everything that is not a bare
            // parameter: a type that merely mentions one — `Burst<T>` — has
            // something the invoking impl must supply, but no single ident to
            // bind it to. Generating `Concrete` for it would emit a macro
            // taking no `$t` whose body still says `T`, and the author would
            // meet an unresolved-name error at the invocation site with
            // nothing pointing back here. Reject it where the shape is known.
            None if mentions_any(ty, b.type_params) => {
                return Err(syn::Error::new_spanned(
                    ty,
                    "#[op(fluent)] cannot derive a receiver from this edge: it \
                     mentions one of the op's type parameters but is not itself \
                     a bare type parameter, so the generated macro has no single \
                     ident to bind. Make edge 0 either a bare parameter (`T` → \
                     `Stream<T>`) or fully concrete (`f64` → `Stream<f64>`), or \
                     drop `fluent` and write the method by hand.",
                ));
            }
            None => FluentReceiver::Concrete,
        }
    };
    let self_param = match &receiver {
        FluentReceiver::Generic(id) => Some(id.clone()),
        _ => None,
    };

    // Under a generic receiver, every mention of that parameter becomes the
    // macro's `$t`, so the invoking impl binds the receiver's element type.
    // The other two receivers name no type the impl has to supply, so their
    // macros take no argument and substitute nothing.
    let dollar_t = quote! { $t };
    let sub = |ts: TokenStream2| match &self_param {
        Some(p) => subst_ident(ts, p, &dollar_t),
        None => ts,
    };

    // The method's own generics are the impl's, less the receiver's.
    let method_generics: Vec<&Ident> = b
        .type_params
        .iter()
        .filter(|tp| Some(*tp) != self_param.as_ref())
        .collect();
    let generics = if method_generics.is_empty() {
        quote! {}
    } else {
        quote! { <#(#method_generics),*> }
    };

    // Edges 1.. become `&Stream<_>` parameters; their handles are taken
    // before the wiring closure so it can capture them by value.
    let edge_ids: Vec<Ident> = (1..n).map(|i| format_ident!("__e{i}")).collect();
    let edge_tys: Vec<TokenStream2> = shape
        .edge_val_tys
        .iter()
        .skip(1)
        .map(|ty| sub(quote! { #ty }))
        .collect();
    let edge_params: Vec<TokenStream2> = edge_ids
        .iter()
        .zip(&edge_tys)
        .map(|(id, ty)| quote! { #id: &::wingfoil::fluent::Stream<#ty> })
        .collect();

    let (state_ty, cfg_ty, raw_out) = (b.state_ty, b.cfg_ty, b.out_ty);
    let (init_param, init_arg) = if args.init_arg {
        let ty = sub(quote! { #state_ty });
        (quote! { __init: #ty, }, quote! { __init, })
    } else {
        (quote! {}, quote! {})
    };
    let (cfg_param, cfg_arg) = if is_unit_type(b.cfg_ty) {
        (quote! {}, quote! {})
    } else {
        let ty = sub(quote! { #cfg_ty });
        (quote! { __cfg: #ty, }, quote! { __cfg, })
    };

    let out_ty = sub(quote! { #raw_out });
    // Mirror `expand_builder`'s predicate list exactly, including its
    // deliberate asymmetry: an `init_arg` accumulator is seeded from the call
    // site, so it is `Clone` but need *not* be `Default` (`fold` over a
    // non-`Default` type stays legal).
    let mut preds: Vec<TokenStream2> = b.preds.iter().map(|p| sub(p.clone())).collect();
    // The slot-machinery predicates are added only for types that are a bare
    // generic parameter of the generated method, or the receiver's own element
    // type (which the macro's `$t` names). `macro_rules!` resolves type
    // paths at the *invocation* site, so naming a concrete associated type
    // here (`WindowState<T>`, private to the op's module) would not resolve in
    // the extension trait's file — and does not need to: for a concrete type
    // rustc discharges `Default`/`'static` structurally, without a bound.
    let mut bound = |ty: &Type, bounds: TokenStream2| {
        let is_generic = matches!(ty, Type::Path(p)
            if p.path.get_ident().is_some_and(|id|
                Some(id) == self_param.as_ref() || method_generics.contains(&id)));

        // tuples of generics
        let is_generic_tuple = matches!(ty, Type::Tuple(tuple)
        if !tuple.elems.is_empty()
            && tuple.elems.iter().all(|elem| matches!(elem, Type::Path(p)
                if p.path.get_ident().is_some_and(|id|
                    Some(id) == self_param.as_ref()
                        || method_generics.contains(&id)))));

        if is_generic || is_generic_tuple {
            preds.push(sub(quote! { #ty: #bounds }));
        }
    };
    bound(cfg_ty, quote! { 'static });
    bound(state_ty, quote! { 'static });
    bound(raw_out, quote! { 'static });
    if args.init_arg {
        bound(state_ty, quote! { ::core::clone::Clone });
    } else {
        bound(state_ty, quote! { ::core::default::Default });
        bound(raw_out, quote! { ::core::default::Default });
    }

    // A source has no upstream handle to thread, so it wires through
    // `GraphBuilder::source` rather than `Stream::wire`; everything else about
    // the method — generics, config, output — is identical.
    let body = if matches!(receiver, FluentReceiver::Source) {
        quote! { self.source(move |__b| __b.#name(#init_arg #cfg_arg)) }
    } else {
        quote! {
            #(let #edge_ids = #edge_ids.handle();)*
            self.wire(move |__b, __h| __b.#name(__h, #(#edge_ids,)* #init_arg #cfg_arg))
        }
    };

    let mac = format_ident!("__wf_fluent_{name}");
    let (matcher, invocation, doc_tail) = match &receiver {
        FluentReceiver::Generic(_) => (
            quote! { ($t:ty) },
            format!("{mac}!(T);"),
            "over the trait's element type `T`".to_string(),
        ),
        FluentReceiver::Concrete => {
            let ty = &shape.edge_val_tys[0];
            (
                quote! { () },
                format!("{mac}!();"),
                format!(
                    "over `Stream<{}>`, the concrete receiver its first edge fixes",
                    quote! { #ty }
                ),
            )
        }
        FluentReceiver::Source => (
            quote! { () },
            format!("{mac}!();"),
            "on a `GraphBuilder` extension trait (it is a source — no receiver \
             stream)"
                .to_string(),
        ),
    };
    let doc = format!(
        "Fluent wiring for [`{name}`], generated by `#[op(fluent)]`. Invoke it \
         inside an extension-trait `impl` — `{invocation}` — to define the \
         `{name}` method {doc_tail}."
    );
    Ok(quote! {
        #[doc = #doc]
        #[macro_export]
        macro_rules! #mac {
            #matcher => {
                fn #name #generics (
                    &self,
                    #(#edge_params,)*
                    #init_param
                    #cfg_param
                ) -> ::wingfoil::fluent::Stream<#out_ty>
                where #(#preds),*
                {
                    #body
                }
            };
        }
    })
}

/// Whether `ty` mentions any of `params` at any depth.
///
/// Token-level on purpose. The question [`expand_fluent`] asks is only
/// "does the invoking impl have to supply something for this type", and an
/// occurrence of the parameter's ident anywhere answers yes — no type
/// resolution needed. A false positive (a path segment that merely shares a
/// parameter's name) costs an error telling the author to hand-write the
/// method, which is what the generator did for every non-bare shape before it
/// learned the concrete receiver; a false *negative* is what this exists to
/// prevent, and tokens cannot produce one.
fn mentions_any(ty: &Type, params: &[Ident]) -> bool {
    fn walk(ts: TokenStream2, params: &[Ident]) -> bool {
        ts.into_iter().any(|tt| match tt {
            TokenTree::Ident(id) => params.contains(&id),
            TokenTree::Group(g) => walk(g.stream(), params),
            _ => false,
        })
    }
    walk(ty.to_token_stream(), params)
}

/// Which of the three receiver shapes an op's [generated fluent
/// method](expand_fluent) takes — decided by the op's own `In`, not by the
/// author. A shape that is none of the three is [rejected with a
/// message](expand_fluent), never silently forced into one.
enum FluentReceiver {
    /// Edge 0 is one of the impl's type parameters, so the invoking trait impl
    /// substitutes its element type for it: the macro takes that type as `$t`
    /// (`StreamOps`, and any adapter trait generic in its payload).
    Generic(Ident),
    /// Edge 0 is a fixed type (`&f64` — the statistics ops, the augurs
    /// adapter), so the receiver is `Stream<f64>` and there is nothing for the
    /// invoking impl to supply.
    Concrete,
    /// No edges at all: the receiver is the `GraphBuilder`, and the body wires
    /// through `GraphBuilder::source` (`SourceOps::ticker`, `constant`).
    Source,
}

fn expand(def: &NitroDef) -> TokenStream2 {
    // A graph with input streams cannot run standalone — it expands to
    // `wire` + `nested` only. A self-contained graph gets all four.
    let standalone = if def.inputs.is_empty() {
        let interpreted = expand_interpreted(def);
        let compiled = expand_compiled(def);
        let run = expand_run(def);
        quote! { #interpreted #compiled #run }
    } else {
        quote! {}
    };
    let nested = if def.outs.len() == 1 {
        expand_nested(def)
    } else {
        // A multi-output graph is not nestable (a composite is one node
        // with one output); parsing guarantees this case has no inputs.
        quote! {}
    };
    let vis = &def.wire_fn.vis;
    let name = &def.name;
    // The user's function, verbatim, renamed `wire` and made pub within the
    // module — reusable as ordinary fluent wiring.
    let mut wire_fn = def.wire_fn.clone();
    wire_fn.sig.ident = Ident::new("wire", def.wire_fn.sig.ident.span());
    wire_fn.vis = parse_quote!(pub);
    // An input-only graph's wire fn never touches the builder parameter.
    wire_fn.attrs.push(parse_quote!(#[allow(unused_variables)]));
    quote! {
        #vis mod #name {
            #![allow(clippy::redundant_closure_call, clippy::let_and_return)]
            use super::*;
            use ::wingfoil::fluent::*;
            // No glob for `adapters::statistics`, or any other adapter: they
            // are feature-gated, so a path emitted here fails to resolve for
            // anyone who has not enabled that feature. Adapter ops reach a
            // `nitro!` block the way they reach ordinary fluent code — the
            // user imports the trait, and `use super::*` above carries it in.
            // Called out because `stats` *was* globbed here while it was an
            // ungated top-level module.
            // In-crate `#[op]` forwarders (`__wf_op_*`), so catalog ops reach
            // the generic fallback without an import at the call site. User
            // ops' forwarders arrive through `use super::*`.
            #[allow(unused_imports)]
            use ::wingfoil::ops::*;
            #wire_fn
            #standalone
            #nested
        }
    }
}

fn expand_interpreted(def: &NitroDef) -> TokenStream2 {
    let out_types: Vec<&Type> = def.outs.iter().map(|(_, t)| t).collect();
    let out_names: Vec<&Ident> = def.outs.iter().map(|(n, _)| n).collect();
    let call = if def.builder_by_ref {
        quote! { wire(&__g) }
    } else {
        quote! { wire(__g.clone()) }
    };
    let bind = if out_names.len() == 1 {
        let o = out_names[0];
        quote! { let #o = #call; }
    } else {
        quote! { let (#(#out_names),*) = #call; }
    };
    quote! {
        /// The graph built through [`wire`] — the function as written.
        /// Returns the runner plus a typed handle per output stream.
        pub fn interpreted() -> (
            ::wingfoil::interp::Runner,
            #(::wingfoil::interp::Handle<#out_types>,)*
        ) {
            let __g = ::wingfoil::fluent::GraphBuilder::new();
            #bind
            let __runner = __g.build();
            (__runner, #(#out_names.handle(),)*)
        }
    }
}

/// The tier-agnostic entry point: `run(tier, run_mode, run_for)`, returning
/// the same output tuple whichever engine executes the graph.
///
/// `interpreted()` and `compiled()` are deliberately shaped differently — the
/// first hands back a `Runner` plus handles to read *after* running, the second
/// takes the run bounds and returns values — which is exactly what stops a
/// caller swapping engines behind a flag. This reconciles them, so the
/// interpreted-while-debugging / compiled-in-production workflow is one
/// argument rather than two call shapes (and so a parity test is one line
/// rather than six).
///
/// Emitted only alongside `compiled()`, i.e. for a self-contained graph: one
/// with input streams has no standalone runner on either tier.
///
/// The interpreted arm reads its outputs through `Runner::value`, which clones
/// out of the slot — so this is the one entry point that requires the output
/// types to be `Clone`. `compiled()` moves its locals out and needs no such
/// bound.
fn expand_run(def: &NitroDef) -> TokenStream2 {
    let out_types: Vec<&Type> = def.outs.iter().map(|(_, t)| t).collect();
    let out_names: Vec<&Ident> = def.outs.iter().map(|(n, _)| n).collect();
    quote! {
        /// Run the graph on `tier`, returning each output's final value.
        ///
        /// The two engines are held to identical values *and* tick times, so
        /// the tier changes only *how* the graph runs. Develop against
        /// [`Tier::Interpreted`](::wingfoil::Tier::Interpreted) — it carries
        /// per-node error context and honours the `instrument-*` span features
        /// — and deploy on
        /// [`Tier::Compiled`](::wingfoil::Tier::Compiled);
        /// `Tier::default()` picks between them from `WINGFOIL_TIER` and the
        /// build profile.
        pub fn run(
            tier: ::wingfoil::Tier,
            run_mode: ::wingfoil::RunMode,
            run_for: ::wingfoil::RunFor,
        ) -> ::wingfoil::anyhow::Result<( #(#out_types,)* )> {
            // The run bounds are captured first because the destructuring
            // below binds the graph's *output names* — the user's `let`
            // idents, which this macro does not control. A graph with an
            // output called `run_mode` would otherwise shadow the parameter
            // between here and the `run` call.
            let __run_mode = run_mode;
            let __run_for = run_for;
            match tier {
                ::wingfoil::Tier::Interpreted => {
                    let (mut __runner, #(#out_names,)*) = interpreted();
                    __runner.run(__run_mode, __run_for)?;
                    ::core::result::Result::Ok(( #(__runner.value(#out_names),)* ))
                }
                ::wingfoil::Tier::Compiled => compiled(__run_mode, __run_for),
            }
        }
    }
}

/// Which monomorphized expansion a per-node snippet is emitted into. The
/// two differ only in where an op's engine context comes from: `compiled`
/// owns the kernel; `nested` runs inside a composite closure whose
/// schedules land in a private queue (`__q`) keyed by inner node index.
#[derive(Clone, Copy)]
enum Target {
    Compiled,
    Nested,
}

/// The error context attached to one node's lifecycle call, baked into the
/// expansion as a `&'static str`.
///
/// The interpreted engine wraps every hook with `node {i} ({label}) {hook}`
/// (see `interp.rs`), where `label` is the op's shortened `type_name`. Without
/// this the compiled tiers propagated bare — so the identical graph reported
/// `node 5 (Map) cycle: …` interpreted and just `…` compiled, in the tier a
/// debugger is least likely to be attached to.
///
/// The macro can do better than `type_name` here: it knows the **binding name**
/// the user wrote, so the label reads `odd_str: map` rather than `Map`
/// (intermediate nodes fall back to their `wf_anon_N` slot name). It cannot
/// match the interpreted wording exactly — that would mean naming the op type,
/// which the open-op-set design deliberately removes — so it reads differently
/// and more informatively, and the tier is named when it is an island.
///
/// A `&'static str` context costs nothing on the happy path: `Context::context`
/// is a `map_err`, so the label is only ever touched on `Err`, and there is no
/// formatting or allocation on either path.
fn node_context(target: Target, idx: usize, node: &NodeDef, hook: &str) -> LitStr {
    // An island's inner error surfaces *inside* the outer engine's own
    // `node {j} (Composite) cycle` context, so the qualifier is what tells the
    // two apart in the stacked message.
    let scope = match target {
        Target::Compiled => "node",
        Target::Nested => "island node",
    };
    LitStr::new(
        &format!("{scope} {idx} ({}: {}) {hook}", node.name, node.method()),
        Span::call_site(),
    )
}

fn ctx_expr(target: Target, idx: usize) -> TokenStream2 {
    match target {
        Target::Compiled => quote! { ::wingfoil::op::Ctx::new(&mut __k, #idx) },
        Target::Nested => {
            quote! {
                ::wingfoil::op::Ctx::nested(
                    __now, __wall_time, __start_time, &mut __q, #idx,
                )
            }
        }
    }
}

/// cfg + state + value-slot declarations for one node — **uniform for every
/// op**: the plain call arguments become the `__cfg` local (one value, or a
/// tuple in call order), and the state and value slots are seeded through the
/// op's `_seed_state` / `_seed_value` forwarders. The macro writes no types
/// anywhere; inference resolves them through the forwarder calls (fold's
/// hand-written seeds clone the accumulator init into both, so a passive
/// read before the first tick sees `init` — legacy parity).
fn node_decl(node: &NodeDef) -> TokenStream2 {
    // Inputs have no storage here — their value/tick are read from the outer
    // graph in the `nested` prologue.
    if node.is_input() {
        return quote! {};
    }
    let name = &node.name;
    let cfg = format_ident!("__cfg_{}", name);
    let state = format_ident!("__state_{}", name);
    let value = format_ident!("__v_{}", name);
    let seed_state = node.forwarder("seed_state");
    let seed_value = node.forwarder("seed_value");
    let cfg_decl = if node.has_cfg() {
        let e = node.cfg_expr();
        quote! { let mut #cfg = #e; }
    } else {
        quote! {}
    };
    let cfg_ref = if node.has_cfg() {
        quote! { &#cfg }
    } else {
        quote! { &() }
    };
    quote! {
        #cfg_decl
        let mut #state = #seed_state(#cfg_ref);
        let mut #value = #seed_value(#cfg_ref);
    }
}

/// Passthrough statements interleaved with node declarations in source
/// order: a config expression must see exactly the passthrough bindings
/// that preceded its wiring statement in `wire()` (shadowing included).
fn interleaved_setup(def: &NitroDef) -> Vec<TokenStream2> {
    let mut setup: Vec<TokenStream2> = Vec::new();
    let mut passthrough = def.passthrough.iter().peekable();
    for (i, node) in def.nodes.iter().enumerate() {
        while let Some((_, stmt)) = passthrough.next_if(|(pos, _)| *pos <= i) {
            setup.push(quote! { #stmt });
        }
        setup.push(node_decl(node));
    }
    for (_, stmt) in passthrough {
        setup.push(quote! { #stmt });
    }
    setup
}

/// The start call for one node: `_start` for plain configs, `_start_owned`
/// for literal-closure configs (which the start convention cannot see — the
/// forwarder is a no-op unless the op overrides `start`, in which case it
/// must hand-write its forwarders). `Op::start` has a no-op default, so
/// calling unconditionally costs nothing after monomorphization.
fn node_start(target: Target, idx: usize, node: &NodeDef) -> TokenStream2 {
    let cfg = format_ident!("__cfg_{}", node.name);
    let state = format_ident!("__state_{}", node.name);
    let ctx = ctx_expr(target, idx);
    let cfg_arg = if node.has_cfg() {
        quote! { &mut #cfg }
    } else {
        quote! { &mut () }
    };
    let stage = node.stage_arg();
    let fwd = if node.closure.is_some() {
        node.forwarder("start_owned")
    } else {
        node.forwarder("start")
    };
    let label = node_context(target, idx, node, "start");
    quote! {
        {
            let mut __ctx = #ctx;
            ::wingfoil::anyhow::Context::context(
                #fwd(#stage #cfg_arg, &mut #state, &mut __ctx),
                #label,
            )?;
        }
    }
}

/// One end-of-run lifecycle call (`stop` or `teardown`) for one node, run at
/// the loop tail. Unlike `start`, cleanup is **error-safe**: a hook error is
/// captured into `__first_err` (first-error-wins) rather than propagated, so
/// every node's stop and teardown still run after an earlier abort — mirroring
/// the interpreted `Runner`. Closure-config nodes route through the `_owned`
/// forwarder, threading the literal closure through by value (as `cycle_owned`
/// does) so a `finally` closure is available to its `teardown`.
fn node_lifecycle(def: &NitroDef, target: Target, idx: usize, hook: &str) -> TokenStream2 {
    let node = &def.nodes[idx];
    let cfg = format_ident!("__cfg_{}", node.name);
    let state = format_ident!("__state_{}", node.name);
    let ctx = ctx_expr(target, idx);
    let input = lifecycle_input(def, node);
    let cfg_arg = if node.has_cfg() {
        quote! { &mut #cfg }
    } else {
        quote! { &mut () }
    };
    let stage = node.stage_arg();
    let call = match &node.closure {
        Some(f) => {
            let fwd = node.forwarder(&format!("{hook}_owned"));
            quote! { #fwd(#stage #f, #cfg_arg, &mut #state, #input, &mut __ctx) }
        }
        None => {
            let fwd = node.forwarder(hook);
            quote! { #fwd(#stage #cfg_arg, &mut #state, #input, &mut __ctx) }
        }
    };
    let label = node_context(target, idx, node, hook);
    quote! {
        {
            let mut __ctx = #ctx;
            if let ::core::result::Result::Err(__e) =
                ::wingfoil::anyhow::Context::context(#call, #label)
            {
                __first_err.get_or_insert(__e);
            }
        }
    }
}

/// The order a cycle dispatches the nodes in: ascending `(layer, index)`,
/// where a node's layer is the longest path to it over every upstream edge,
/// active or passive.
///
/// This is the interpreted `Runner`'s drain order (`interp.rs`,
/// `Builder::build`), and matching it is the point. Wiring order is a valid
/// schedule too — every node still runs after everything it reads, and every
/// value comes out the same — but it orders two nodes with no path between
/// them differently whenever their branches differ in depth. That is invisible
/// to pure ops and visible to anything with a side effect: two sinks, or state
/// one branch resets and another reads. The tiers would then disagree on what
/// a program *does*, which is the one thing they must not.
///
/// Only the per-cycle dispatch follows this order. Declarations and
/// `start` / `stop` / `teardown` stay in wiring order, as they are in the
/// interpreted engine.
fn dispatch_order(def: &NitroDef) -> Vec<usize> {
    let mut layer = vec![0usize; def.nodes.len()];
    for (i, node) in def.nodes.iter().enumerate() {
        // `refs` only ever point backwards, so every upstream layer is final.
        layer[i] = node.refs.iter().map(|&u| layer[u] + 1).max().unwrap_or(0);
    }
    let mut order: Vec<usize> = (0..def.nodes.len()).collect();
    // Stable, so wiring order breaks ties within a layer.
    order.sort_by_key(|&i| layer[i]);
    order
}

/// The dispatch line for one node: condition, forwarder cycle call, tick
/// flag. The condition composes, per edge, a passive-mask guard
/// (`__WF_OP_<M>_PASSIVE`, sample's data edge), plus the activation-const
/// guards for busy-poll (`always`) and callback (`schedules`/`threaded`)
/// activation — all consts, folded away after monomorphization for the ops
/// that do not use them.
fn node_dispatch(def: &NitroDef, target: Target, i: usize) -> TokenStream2 {
    let node = &def.nodes[i];
    let name = &node.name;
    let cfg = format_ident!("__cfg_{}", name);
    let state = format_ident!("__state_{}", name);
    let value = format_ident!("__v_{}", name);
    let ticked = format_ident!("__t_{}", name);
    let idx = i;
    let act = node.op_const("ACTIVATION");
    let passive = node.op_const("PASSIVE");

    // A variadic op is all-active by construction, so it needs no per-edge
    // passive-mask guard — and must not have one: the mask is a `u32`, so a
    // fan-in wider than 32 would shift past its width.
    let mut cond_parts: Vec<TokenStream2> = node
        .refs
        .iter()
        .enumerate()
        .map(|(pos, &u)| {
            let t = format_ident!("__t_{}", def.nodes[u].name);
            if node.variadic {
                return quote! { #t };
            }
            let p = pos as u32;
            quote! { (((#passive >> #p) & 1) == 0 && #t) }
        })
        .collect();
    cond_parts.push(quote! { #act.always });
    cond_parts.push(quote! { (#act.callback_activated() && __dirty[#idx]) });
    let cond = quote! { #(#cond_parts)||* };

    let input = cycle_input(def, node);
    let cfg_arg = if node.has_cfg() {
        quote! { &mut #cfg }
    } else {
        quote! { &mut () }
    };
    // A literal closure goes by value as a DIRECT argument so rustc defers
    // its signature inference until `input` has resolved the op's value
    // types (behind `&mut` that deferral does not apply); it is a zero-cost
    // ZST rebuilt each cycle. Non-closure configs were hoisted once into
    // `__cfg_<name>` by `node_decl`.
    let stage = node.stage_arg();
    let cycle_call = match &node.closure {
        Some(f) => {
            let fwd = node.forwarder("cycle_owned");
            quote! { #fwd(#stage #f, #cfg_arg, &mut #state, #input, &mut __ctx) }
        }
        None => {
            let fwd = node.forwarder("cycle");
            quote! { #fwd(#stage #cfg_arg, &mut #state, #input, &mut __ctx) }
        }
    };
    let ctx = ctx_expr(target, idx);
    // `?` propagates an op error out of the enclosing `compiled()` fn or the
    // `nested()` composite closure — both return `anyhow::Result`. The
    // `context` names the node on the way out, matching what the interpreted
    // engine attaches (see `node_context`).
    let label = node_context(target, idx, node, "cycle");
    let call = quote! {
        {
            let mut __ctx = #ctx;
            match ::wingfoil::anyhow::Context::context(#cycle_call, #label)? {
                ::wingfoil::op::Tick::Value(__val) => {
                    #value = __val;
                    true
                }
                ::wingfoil::op::Tick::Silent(__val) => {
                    #value = __val;
                    false
                }
                ::wingfoil::op::Tick::Quiet => false,
            }
        }
    };
    // Every node gets a named tick flag: downstream cycle inputs are uniform
    // `(value, tick)` pairs, so any consumer may read it. `let _` silences
    // the terminal-node case.
    quote! { let #ticked = (#cond) && #call; let _ = #ticked; }
}

fn expand_compiled(def: &NitroDef) -> TokenStream2 {
    let n = def.nodes.len();
    // Whether the graph holds a busy-poll (`Activation::ALWAYS`) source — the
    // OR of every op's `ACTIVATION` const, folded at compile time exactly like
    // the island's `callback_activated` flag below.
    //
    // The dispatch condition in `node_dispatch` already cycles an `always` node
    // unconditionally, but that is only half of what a poll source needs: a
    // realtime `begin_cycle` *parks* until the next scheduled callback, so a
    // graph whose only source polls would sleep instead of spinning. The
    // interpreted `Runner` sets this from its `has_always` flag; the compiled
    // tier had no equivalent, which is why `poll` was not expressible here.
    let act_consts: Vec<Ident> = def
        .nodes
        .iter()
        .filter(|node| !node.is_input())
        .map(|node| node.op_const("ACTIVATION"))
        .collect();
    // Parenthesised: this is an `||` chain spliced into larger conditions, and
    // `&&` binds tighter — without the parens `#spins && cond` would parse as
    // `.. || (last.always && cond)` and fire whenever *any* op is `always`.
    let spins = quote! { (false #(|| #act_consts.always)*) };
    let setup = interleaved_setup(def);
    let mut starts = Vec::new();
    let mut body = Vec::new();
    let mut stops = Vec::new();
    let mut teardowns = Vec::new();
    for (i, node) in def.nodes.iter().enumerate() {
        starts.push(node_start(Target::Compiled, i, node));
        stops.push(node_lifecycle(def, Target::Compiled, i, "stop"));
        teardowns.push(node_lifecycle(def, Target::Compiled, i, "teardown"));
    }
    for i in dispatch_order(def) {
        body.push(node_dispatch(def, Target::Compiled, i));
    }

    let out_types: Vec<&Type> = def.outs.iter().map(|(_, t)| t).collect();
    let out_values: Vec<TokenStream2> =
        def.outs.iter().map(|(o, _)| output_value_expr(o)).collect();

    quote! {
        /// The same graph, fully monomorphized: node state in locals, tick
        /// propagation as bools, every `Op::cycle` (closures included)
        /// visible to the compiler. Derived from the same tokens as
        /// `interpreted`, so the two cannot drift.
        // A side-effect-only sink (`finally`, `print`, `for_each`) is a node
        // with no downstream and no output slot read, so its `__v_`/`__state_`
        // locals are write-only — allowed, as in `nested`.
        #[allow(unused_mut, unused_variables, unused_assignments)]
        pub fn compiled(
            run_mode: ::wingfoil::RunMode,
            run_for: ::wingfoil::RunFor,
        ) -> ::wingfoil::anyhow::Result<( #(#out_types,)* )> {
            // A busy-poll source is wall-clock and realtime-only, exactly as in
            // the interpreted `Runner` — a reachable caller error, so `bail!`
            // rather than `assert!` (see CLAUDE.md's error-handling rules).
            if #spins && !::core::matches!(run_mode, ::wingfoil::RunMode::RealTime) {
                ::wingfoil::anyhow::bail!(
                    "graphs with poll sources require RunMode::RealTime — there is \
                     nothing to busy-poll in a deterministic historical replay"
                );
            }
            let mut __k = ::wingfoil::Kernel::new(run_mode, run_for);
            // Busy-spin: never park, so the poll closure runs every cycle.
            if #spins {
                __k.set_spin(true);
            }
            #(#setup)*
            // Cleanup (stop/teardown) must run even when `start` or a cycle
            // aborts, so the run phase is an immediately-invoked closure whose
            // `?` is *captured* into `__first_err` rather than early-returning
            // out of `compiled`. After it, every node's `stop` then `teardown`
            // runs in node order — each get-or-inserting its error — and the
            // outputs are returned only if nothing errored. This mirrors the
            // interpreted `Runner`: cleanup always runs, first error wins.
            let mut __first_err: ::core::option::Option<::wingfoil::anyhow::Error> =
                ::core::option::Option::None;
            let __run = (|| -> ::wingfoil::anyhow::Result<()> {
                #(#starts)*
                let mut __dirty = [false; #n];
                while __k.begin_cycle(&mut __dirty) {
                    #(#body)*
                    __k.end_cycle(&mut __dirty);
                }
                ::core::result::Result::Ok(())
            })();
            if let ::core::result::Result::Err(__e) = __run {
                __first_err = ::core::option::Option::Some(__e);
            }
            #(#stops)*
            #(#teardowns)*
            match __first_err {
                ::core::option::Option::Some(__e) => ::core::result::Result::Err(__e),
                ::core::option::Option::None => {
                    ::core::result::Result::Ok(( #(#out_values,)* ))
                }
            }
        }
    }
}

/// The whole graph as a single node ("compiled island") mounted in an
/// interpreted graph. One closure owns all inner state; inner dispatch is
/// the same monomorphized straight-line code `compiled` emits, with inner
/// schedules demultiplexed through a private `TimeQueue` — only the
/// earliest is forwarded to the outer kernel.
fn expand_nested(def: &NitroDef) -> TokenStream2 {
    let n = def.nodes.len();
    let (out_name, out_ty) = &def.outs[0];
    let out_t = format_ident!("__t_{}", out_name);
    let out_v = output_value_expr(out_name);
    // Whether the island can be activated by kernel callbacks: the OR of
    // every inner op's `ACTIVATION` const — a handful of const bools,
    // evaluated once at wiring time.
    let act_consts: Vec<Ident> = def
        .nodes
        .iter()
        .filter(|node| !node.is_input())
        .map(|node| node.op_const("ACTIVATION"))
        .collect();
    let callback_activated = quote! {
        false #(|| #act_consts.callback_activated())*
    };
    // Whether the island holds a busy-poll op, declared outward so the outer
    // engine cycles the composite every cycle and its kernel spins rather than
    // parks. Parenthesised for the same precedence reason as `expand_compiled`.
    let island_spins = quote! {
        (false #(|| #act_consts.always)*)
    };
    let setup = interleaved_setup(def);
    let mut starts = Vec::new();
    let mut body = Vec::new();
    let mut stops = Vec::new();
    let mut teardowns = Vec::new();
    for (i, node) in def.nodes.iter().enumerate() {
        if node.is_input() {
            continue;
        }
        starts.push(node_start(Target::Nested, i, node));
        stops.push(node_lifecycle(def, Target::Nested, i, "stop"));
        teardowns.push(node_lifecycle(def, Target::Nested, i, "teardown"));
    }
    // An input sits at layer 0 whatever its depth in the outer graph, which the
    // island cannot see. So the island's order is the interpreted order of this
    // sub-graph taken alone — the same as the flat wiring when the inputs are
    // equally deep outside, and not otherwise (`tests/tier_dispatch_order.rs`
    // pins both).
    for i in dispatch_order(def) {
        if !def.nodes[i].is_input() {
            body.push(node_dispatch(def, Target::Nested, i));
        }
    }

    let in_names: Vec<&Ident> = def.inputs.iter().map(|(name, _)| name).collect();
    let in_tys: Vec<&Type> = def.inputs.iter().map(|(_, ty)| ty).collect();
    let slot_ids: Vec<Ident> = in_names
        .iter()
        .map(|name| format_ident!("__slot_{}", name))
        .collect();
    let ix_ids: Vec<Ident> = in_names
        .iter()
        .map(|name| format_ident!("__ix_{}", name))
        .collect();
    let t_ids: Vec<Ident> = in_names
        .iter()
        .map(|name| format_ident!("__t_{}", name))
        .collect();
    let v_ids: Vec<Ident> = in_names
        .iter()
        .map(|name| format_ident!("__v_{}", name))
        .collect();
    // Only inputs consumed through a *non-passive* edge activate the
    // composite (sample's data edge must not). Per input, OR the passive-mask
    // guards of every consuming edge — consts, evaluated once at wiring.
    let input_active_exprs: Vec<TokenStream2> = def
        .inputs
        .iter()
        .enumerate()
        .map(|(input_ix, _)| {
            let mut parts: Vec<TokenStream2> = Vec::new();
            for consumer in def.nodes.iter().filter(|node| !node.is_input()) {
                let passive = consumer.op_const("PASSIVE");
                for (pos, &u) in consumer.refs.iter().enumerate() {
                    if u == input_ix {
                        let p = pos as u32;
                        parts.push(quote! { (((#passive >> #p) & 1) == 0) });
                    }
                }
            }
            quote! { false #(|| #parts)* }
        })
        .collect();
    let ticked_bind = if def.inputs.is_empty() {
        quote! {}
    } else {
        quote! { let __ticked = __g.__ticked(); }
    };

    quote! {
        /// The whole graph mounted as a **single compiled node** in an
        /// interpreted graph under construction. The outer engine pays one
        /// dyn call per activation for the entire sub-graph; inside, state
        /// lives in one closure and dispatch is monomorphized straight-line
        /// code — the same code `compiled` emits. Inner schedules (tickers,
        /// delays) are demultiplexed through a private queue; only the
        /// earliest is forwarded to the outer kernel.
        #[allow(unused_mut, unused_variables, unused_assignments)]
        pub fn nested(
            __g: &::wingfoil::fluent::GraphBuilder,
            #(#in_names: &::wingfoil::fluent::Stream<#in_tys>,)*
        ) -> ::wingfoil::fluent::Stream<#out_ty> {
            #(#setup)*
            #ticked_bind
            #(
                let #slot_ids = #in_names.__slot();
                let #ix_ids = #in_names.handle().index();
            )*
            let mut __q = ::wingfoil::TimeQueue::<usize>::new();
            let mut __dirty = [false; #n];
            let mut __active: ::std::vec::Vec<usize> = ::std::vec::Vec::new();
            let mut __passive: ::std::vec::Vec<usize> = ::std::vec::Vec::new();
            #(
                if #input_active_exprs {
                    __active.push(#ix_ids);
                } else {
                    __passive.push(#ix_ids);
                }
            )*
            __g.__composite(__active, __passive, #callback_activated, #island_spins, move |__ctx, __phase| {
                let __now = __ctx.time();
                // The outer cycle's wall snap, taken once and shared by every
                // inner node's `Ctx`. Per-node `NanoTime::now()` reads used to
                // cost the island ~24 ns per node per activation.
                let __wall_time = __ctx.wall_time();
                let __start_time = __ctx.start_time();
                match __phase {
                    ::wingfoil::op::CompositePhase::Start => {
                        #(#starts)*
                        if let Some(__t) = __q.next_time() {
                            __ctx.schedule(__t);
                        }
                        return ::core::result::Result::Ok(::wingfoil::op::Tick::Quiet);
                    }
                    // End-of-run cleanup, driven by the outer engine calling
                    // the composite node's stop/teardown. Error-safe: every
                    // inner op's hook runs, first error wins — the same
                    // contract `compiled` and the interpreted `Runner` honour.
                    ::wingfoil::op::CompositePhase::Stop => {
                        let mut __first_err:
                            ::core::option::Option<::wingfoil::anyhow::Error> =
                            ::core::option::Option::None;
                        #(#stops)*
                        return match __first_err {
                            ::core::option::Option::Some(__e) => {
                                ::core::result::Result::Err(__e)
                            }
                            ::core::option::Option::None => {
                                ::core::result::Result::Ok(::wingfoil::op::Tick::Quiet)
                            }
                        };
                    }
                    ::wingfoil::op::CompositePhase::Teardown => {
                        let mut __first_err:
                            ::core::option::Option<::wingfoil::anyhow::Error> =
                            ::core::option::Option::None;
                        #(#teardowns)*
                        return match __first_err {
                            ::core::option::Option::Some(__e) => {
                                ::core::result::Result::Err(__e)
                            }
                            ::core::option::Option::None => {
                                ::core::result::Result::Ok(::wingfoil::op::Tick::Quiet)
                            }
                        };
                    }
                    ::wingfoil::op::CompositePhase::Cycle => {}
                }
                for __d in __dirty.iter_mut() {
                    *__d = false;
                }
                while let Some(__ix) = __q.pop_if_pending(__now) {
                    __dirty[__ix] = true;
                }
                #(
                    let #t_ids = __ticked.borrow()[#ix_ids];
                    let #v_ids = #slot_ids.borrow();
                )*
                #(#body)*
                if let Some(__t) = __q.next_time() {
                    __ctx.schedule(__t);
                }
                ::core::result::Result::Ok(if #out_t {
                    ::wingfoil::op::Tick::Value(::core::clone::Clone::clone(&#out_v))
                } else {
                    ::wingfoil::op::Tick::Quiet
                })
            })
        }
    }
}

/// The value expression for an output node (`o` is a resolved node name):
/// its `__v_<name>` slot. Every op — unit-valued sources included — keeps a
/// slot, seeded through its `_seed_value` forwarder.
fn output_value_expr(o: &Ident) -> TokenStream2 {
    let v = format_ident!("__v_{}", o);
    quote! { #v }
}

/// A `&`-expression for reading an upstream's current value. An input
/// upstream's local is a borrow guard on the outer graph's slot, so it is
/// re-borrowed rather than referenced.
fn upstream_value_expr(def: &NitroDef, ix: usize) -> TokenStream2 {
    let up = &def.nodes[ix];
    let ident = format_ident!("__v_{}", up.name);
    if up.is_input() {
        quote! { &*#ident }
    } else {
        quote! { &#ident }
    }
}

/// The uniform cycle input: one `(value, tick)` pair per edge, in edge order
/// (`()` for sources). The op's `_cycle` forwarder adapts the pairs to its
/// declared `In` shape — value-only, tick-flagged, or pairs-verbatim — so
/// the macro carries no per-op input-shape knowledge at all.
fn cycle_input(def: &NitroDef, node: &NodeDef) -> TokenStream2 {
    if node.refs.is_empty() {
        return quote! { () };
    }
    let pairs = node.refs.iter().map(|&u| {
        let v = upstream_value_expr(def, u);
        let t = format_ident!("__t_{}", def.nodes[u].name);
        quote! { (#v, #t) }
    });
    // A variadic op takes the same pairs as a *slice*, which is what lets one
    // forwarder signature serve a fan-in of any width (a tuple impl would cap
    // at whatever arity the crate spelled out).
    if node.variadic {
        return quote! { &[ #(#pairs,)* ] };
    }
    quote! { ( #(#pairs,)* ) }
}

/// The input passed to a node's `stop`/`teardown` forwarder. It has the same
/// `#pairs_ty` shape as [`cycle_input`] — the forwarders take it purely so
/// rustc anchors the op's generics (and a literal-closure config's argument
/// types) exactly as `cycle` does — but the hook ignores it, so the tick flags
/// are the literal `false` (the per-cycle `__t_<name>` locals are scoped to the
/// dispatch loop / cycle phase and are out of scope at the cleanup tail) and an
/// input edge is read straight from its captured slot rather than the
/// cycle-phase borrow guard.
fn lifecycle_input(def: &NitroDef, node: &NodeDef) -> TokenStream2 {
    if node.refs.is_empty() {
        return quote! { () };
    }
    let pairs = node.refs.iter().map(|&u| {
        let up = &def.nodes[u];
        let v = if up.is_input() {
            let slot = format_ident!("__slot_{}", up.name);
            quote! { &*#slot.borrow() }
        } else {
            let ident = format_ident!("__v_{}", up.name);
            quote! { &#ident }
        };
        quote! { (#v, false) }
    });
    if node.variadic {
        return quote! { &[ #(#pairs,)* ] };
    }
    quote! { ( #(#pairs,)* ) }
}

// ---------------------------------------------------------------------------
// latency_stages! — the shared latency-record generator
// ---------------------------------------------------------------------------
//
// Moved here from `wingfoil-derive` so that the shared latency data layer
// (`runtime::latency`) has no dependency on the legacy tree. The legacy
// `wingfoil` crate re-exports this macro, so `wingfoil::latency_stages!` is
// unchanged for legacy callers.

struct LatencyStagesInput {
    visibility: Visibility,
    name: Ident,
    stages: Vec<Ident>,
    type_name_override: Option<LitStr>,
}

impl Parse for LatencyStagesInput {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let attrs = input.call(Attribute::parse_outer)?;
        let mut type_name_override: Option<LitStr> = None;
        for attr in &attrs {
            if attr.path().is_ident("type_name") {
                if type_name_override.is_some() {
                    return Err(syn::Error::new_spanned(
                        attr,
                        "duplicate #[type_name(...)] attribute",
                    ));
                }
                let lit: LitStr = attr.parse_args().map_err(|_| {
                    syn::Error::new_spanned(
                        attr,
                        "expected #[type_name(\"...\")] with a single string literal",
                    )
                })?;
                type_name_override = Some(lit);
            } else {
                return Err(syn::Error::new_spanned(
                    attr,
                    "unrecognized attribute on latency_stages!; only #[type_name(\"...\")] is supported",
                ));
            }
        }

        let visibility: Visibility = input.parse()?;
        let name: Ident = input.parse()?;
        let content;
        braced!(content in input);
        let list = Punctuated::<Ident, Token![,]>::parse_terminated(&content)?;
        let stages: Vec<Ident> = list.into_iter().collect();
        if stages.is_empty() {
            return Err(syn::Error::new(
                name.span(),
                "latency_stages! requires at least one stage",
            ));
        }
        Ok(LatencyStagesInput {
            visibility,
            name,
            stages,
            type_name_override,
        })
    }
}

/// Convert `snake_case` to `PascalCase`. Used to name the per-op extension
/// trait `#[op]` hangs its generated `Builder` method on
/// (`rolling_mean` → `__WfBuildRollingMean`), so two ops in one module never
/// collide.
fn snake_to_pascal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut upper = true;
    for ch in s.chars() {
        if ch == '_' {
            upper = true;
        } else if upper {
            out.extend(ch.to_uppercase());
            upper = false;
        } else {
            out.push(ch);
        }
    }
    out
}

/// Convert `PascalCase` to `snake_case`. Used to derive the per-struct stage module name.
fn pascal_to_snake(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for (i, ch) in s.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i != 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Declare a fixed-size, named-field latency record suitable for embedding in
/// a `#[repr(C)]` payload. Each field is a `u64` nanosecond timestamp.
///
/// The macro generates:
/// - A `#[repr(C)]` struct with one `pub <field>: u64` per stage.
/// - An `impl wingfoil::latency::Latency` for the struct (gives slice access
///   by index).
/// - A nested module with one zero-sized marker per stage, each implementing
///   `wingfoil::latency::Stage<Self>` with the stage's compile-time index. Use
///   those markers as the type parameter to `.stamp::<S>()`.
///
/// # No imports required
///
/// Every path in the expansion is absolute — `::wingfoil::latency::Latency`,
/// `::wingfoil::latency::Stage`, and serde through wingfoil's own re-export —
/// so invoking the macro needs nothing in scope but the macro itself. It used
/// to expand to bare `Latency` / `Stage` and `::serde`, which meant every call
/// site had to import two traits it never named and depend on serde directly;
/// wingfoil's own examples carried a comment apologising for it.
///
/// You still need the traits in scope to *call* their methods
/// (`MyLatency::stage_names()`, `record.stamps()`) — that is ordinary Rust,
/// not a macro requirement.
///
/// One path is deliberately not absolute: the `ZeroCopySend` impl is gated on
/// `#[cfg(feature = "iceoryx2")]`, which is evaluated against the **calling**
/// crate's features and names `::iceoryx2` directly. A crate that wants that
/// impl therefore needs its own `iceoryx2` feature and dependency — the impl
/// is for the caller's type, so it cannot be emitted from wingfoil.
///
/// # Example
///
/// ```rust,ignore
/// use wingfoil::*;
///
/// latency_stages! {
///     pub TradeLatency {
///         ingest,
///         decode,
///         strategy,
///         publish,
///     }
/// }
///
/// // Markers live in a snake_case sub-module named after the struct:
/// use trade_latency::strategy;
/// let stamped = upstream.stamp::<strategy>();
/// ```
#[proc_macro]
pub fn latency_stages(item: TokenStream) -> TokenStream {
    let input = parse_macro_input!(item as LatencyStagesInput);
    let LatencyStagesInput {
        visibility,
        name,
        stages,
        type_name_override,
    } = input;

    let n = stages.len();
    let module_name = Ident::new(&pascal_to_snake(&name.to_string()), Span::call_site());
    let stage_strs: Vec<String> = stages.iter().map(|i| i.to_string()).collect();
    let stage_indices: Vec<usize> = (0..n).collect();
    let field_names = &stages;
    let marker_names = &stages;
    let zero_copy_send_body = match type_name_override {
        Some(lit) => quote! {
            unsafe fn type_name() -> &'static str { #lit }
        },
        None => quote! {},
    };

    let expanded = quote! {
        #[repr(C)]
        #[derive(
            ::std::clone::Clone, ::std::marker::Copy,
            ::std::fmt::Debug, ::std::default::Default,
            ::std::cmp::PartialEq, ::std::cmp::Eq,
            ::std::hash::Hash,
            ::wingfoil::__serde::Serialize, ::wingfoil::__serde::Deserialize,
        )]
        // The derives above resolve `serde` through wingfoil's own re-export,
        // so the calling crate does not need serde as a direct dependency.
        // `serde(crate = ...)` is what redirects the *generated* code's paths;
        // without it the impls would still name `::serde` internally.
        #[serde(crate = "::wingfoil::__serde")]
        #visibility struct #name {
            #( pub #field_names: u64, )*
        }

        impl ::wingfoil::latency::Latency for #name {
            const N: usize = #n;
            fn stage_names() -> &'static [&'static str] {
                &[ #( #stage_strs ),* ]
            }
            #[inline]
            fn stamps(&self) -> &[u64] {
                // SAFETY: `#[repr(C)]` struct of N consecutive u64 fields has
                // the same memory layout as `[u64; N]`.
                unsafe {
                    ::std::slice::from_raw_parts(
                        self as *const Self as *const u64,
                        <Self as ::wingfoil::latency::Latency>::N,
                    )
                }
            }
            #[inline]
            fn stamp_mut(&mut self, idx: usize) -> &mut u64 {
                assert!(
                    idx < <Self as ::wingfoil::latency::Latency>::N,
                    "stage index out of bounds",
                );
                // SAFETY: see `stamps`; idx is bounds-checked above.
                unsafe { &mut *((self as *mut Self as *mut u64).add(idx)) }
            }
        }

        // SAFETY: `#[repr(C)]` packed `u64` fields are self-contained and
        // have a uniform memory representation, satisfying `ZeroCopySend`'s
        // invariants. Only emitted when the `iceoryx2` feature is on
        // in the consuming crate.
        #[cfg(feature = "iceoryx2")]
        unsafe impl ::iceoryx2::prelude::ZeroCopySend for #name {
            #zero_copy_send_body
        }

        #[allow(non_snake_case, non_camel_case_types)]
        #visibility mod #module_name {
            #(
                /// Compile-time marker for a single latency stage.
                pub struct #marker_names;
                impl ::wingfoil::latency::Stage<super::#name> for #marker_names {
                    const NAME: &'static str = #stage_strs;
                    const INDEX: usize = #stage_indices;
                }
            )*
        }
    };

    expanded.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse_quote;

    /// `feedback_loop` closes a cycle just as `feedback` does, so a compiled
    /// graph refuses it with the same advice rather than the generic "no
    /// forwarder" message.
    #[test]
    fn feedback_loop_is_refused_with_the_feedback_advice() {
        let advice = |m| non_op_method_advice(m).expect("advised");
        assert!(advice("feedback_loop").contains("closes a cycle"));
        assert_eq!(
            advice("feedback_loop").replace("feedback_loop", "feedback"),
            advice("feedback")
        );
    }

    /// A source or a combinator node for [`dispatch_order`], which reads
    /// nothing of a node but its upstream indices.
    fn node(name: &str, refs: &[usize]) -> NodeDef {
        NodeDef {
            name: Ident::new(name, Span::call_site()),
            method: Some(Ident::new("map", Span::call_site())),
            refs: refs.to_vec(),
            plain: Vec::new(),
            closure: None,
            variadic: false,
            turbofish: None,
        }
    }

    fn order_of(nodes: Vec<NodeDef>) -> Vec<String> {
        let def = NitroDef {
            name: Ident::new("g", Span::call_site()),
            wire_fn: parse_quote! { fn g() {} },
            builder_by_ref: true,
            inputs: Vec::new(),
            outs: Vec::new(),
            nodes,
            passthrough: Vec::new(),
        };
        dispatch_order(&def)
            .into_iter()
            .map(|i| def.nodes[i].name.to_string())
            .collect()
    }

    /// The compiled tiers dispatch by `(layer, index)`, the interpreted
    /// engine's order: a node on a shallower branch runs before one wired
    /// ahead of it on a deeper branch, and wiring order breaks ties.
    #[test]
    fn dispatch_order_is_by_layer_then_wiring_order() {
        // src -> a1 -> a2 -> sink_a, and src -> b1 -> sink_b wired after.
        let order = order_of(vec![
            node("src", &[]),
            node("a1", &[0]),
            node("a2", &[1]),
            node("b1", &[0]),
            node("sink_a", &[2]),
            node("sink_b", &[3]),
        ]);
        assert_eq!(order, ["src", "a1", "b1", "a2", "sink_b", "sink_a"]);
    }

    /// A node's layer is its *longest* path, so a join sits below its deepest
    /// input and never ahead of something it reads.
    #[test]
    fn dispatch_order_puts_a_join_below_its_deepest_input() {
        let order = order_of(vec![
            node("src", &[]),
            node("deep1", &[0]),
            node("deep2", &[1]),
            node("join", &[0, 2]),
            node("side", &[0]),
        ]);
        assert_eq!(order, ["src", "deep1", "side", "deep2", "join"]);
    }

    fn params(names: &[&str]) -> Vec<Ident> {
        names
            .iter()
            .map(|n| Ident::new(n, Span::call_site()))
            .collect()
    }

    /// The predicate that separates [`FluentReceiver::Concrete`] from the
    /// shapes `#[op(fluent)]` must reject.
    ///
    /// `Burst<T>` is the case this exists for: it is not a bare parameter, so
    /// it is not `Generic`, but it is not concrete either — treating it as
    /// `Concrete` would emit a macro taking no `$t` whose body still says `T`.
    #[test]
    fn mentions_any_sees_parameters_at_every_depth() {
        let t = params(&["T"]);
        for ty in [
            parse_quote!(T),
            parse_quote!(Burst<T>),
            parse_quote!(Vec<Option<T>>),
            parse_quote!((T, u64)),
            parse_quote!(&[T]),
        ] {
            let ty: Type = ty;
            assert!(mentions_any(&ty, &t), "{} mentions T", ty.to_token_stream());
        }
    }

    /// The other side: a genuinely concrete edge — the statistics ops' `f64`,
    /// and a generic type whose arguments are all concrete — stays `Concrete`,
    /// so the fixed-receiver shape keeps generating.
    #[test]
    fn mentions_any_ignores_types_with_no_parameter() {
        let t = params(&["T"]);
        for ty in [
            parse_quote!(f64),
            parse_quote!(Burst<u64>),
            parse_quote!(Vec<NanoTime>),
            parse_quote!((u64, bool)),
        ] {
            let ty: Type = ty;
            assert!(
                !mentions_any(&ty, &t),
                "{} mentions no parameter",
                ty.to_token_stream()
            );
        }
    }

    /// An op generic in more than one parameter must trip on any of them, not
    /// just the first.
    #[test]
    fn mentions_any_checks_every_parameter() {
        let ab = params(&["A", "B"]);
        let ty: Type = parse_quote!(Burst<B>);
        assert!(mentions_any(&ty, &ab));
    }

    /// `alias` takes one name or a list, and each one gets a whole forwarder
    /// family of its own — the `build` name's is not displaced.
    #[test]
    fn alias_emits_a_forwarder_family_per_name() {
        let args: OpArgs = parse_quote!(build = switch_op, alias = [kill_switch, halt]);
        let names: Vec<Ident> = args.alias.iter().map(|(n, _)| n.clone()).collect();
        assert_eq!(names, params(&["kill_switch", "halt"]));
        let imp: ItemImpl = parse_quote! {
            impl Op for Halt {
                type Cfg = ();
                type State = ();
                type In<'a> = (&'a u64,);
                type Out = u64;
                const ACTIVATION: Activation = Activation::NONE;
                fn cycle(_: &mut (), _: &mut (), _: (&u64,), _: &mut Ctx<'_>) -> Result<Tick<u64>> {
                    Ok(Tick::Quiet)
                }
            }
        };
        let out = expand_op(&args, &imp).expect("expands").to_string();
        for name in ["switch_op", "kill_switch", "halt"] {
            assert!(
                out.contains(&format!("__wf_op_{name}_cycle ")),
                "{name} cycle"
            );
            let upper = name.to_uppercase();
            assert!(
                out.contains(&format!("__WF_OP_{upper}_ACTIVATION")),
                "{name} const"
            );
        }
    }

    /// A permuted alias takes its pairs in the fluent order and shuffles them
    /// back, and its passive mask follows the edge it names; an order that is
    /// not a permutation of the op's edges is refused at the attribute.
    #[test]
    fn a_permuted_alias_shuffles_its_edges_back() {
        let imp: ItemImpl = parse_quote! {
            impl Op for Pair {
                type Cfg = ();
                type State = ();
                type In<'a> = (&'a u64, &'a bool);
                type Out = u64;
                const ACTIVATION: Activation = Activation::NONE;
                fn cycle(_: &mut (), _: &mut (), _: (&u64, &bool), _: &mut Ctx<'_>) -> Result<Tick<u64>> {
                    Ok(Tick::Quiet)
                }
            }
        };
        let args: OpArgs = parse_quote!(build = pair, passive = [0], alias = swapped(1, 0));
        let out = expand_op(&args, &imp).expect("expands").to_string();
        let swapped = &out[out.find("__WF_OP_SWAPPED_PASSIVE").expect("alias const")..];
        assert!(
            swapped.starts_with("__WF_OP_SWAPPED_PASSIVE : u32 = 2u32"),
            "{swapped:.60}"
        );
        assert!(
            out.contains("let __input = (__input . 1 , __input . 0 ,)"),
            "shuffle"
        );

        for order in [
            quote!(swapped(0)),
            quote!(swapped(0, 0)),
            quote!(swapped(0, 2)),
        ] {
            let args: OpArgs = parse_quote!(build = pair, alias = #order);
            let err = expand_op(&args, &imp).map(|_| ()).expect_err("refused");
            assert!(err.to_string().contains("exactly once"), "{err}");
        }
    }

    /// An alias that repeats a name the op already answers to is a mistake,
    /// and would otherwise surface as a duplicate-definition error on a
    /// generated forwarder nobody wrote.
    #[test]
    fn alias_rejects_a_repeated_name() {
        for attr in [
            quote!(build = switch_op, alias = switch_op),
            quote!(build = switch_op, alias = [kill_switch, kill_switch]),
        ] {
            let err = syn::parse2::<OpArgs>(attr)
                .map(|_| ())
                .expect_err("rejected");
            assert!(err.to_string().contains("repeats a name"), "{err}");
        }
    }

    fn def(item: ItemFn) -> composite::CompositeDef {
        composite::CompositeDef::new(item).unwrap_or_else(|e| panic!("valid composite: {e}"))
    }

    fn halves() -> composite::CompositeDef {
        def(parse_quote! {
            fn halves(src: &Stream<u64>, k: u64, f: F) -> (Stream<u64>, Stream<u64>) {
                let low = src.map_filter(move |v: &u64| (*v, *v < k));
                let high = low.map(f);
                (low, high)
            }
        })
    }

    /// Inlining renames into the call site: stream parameters to the streams
    /// passed, a plain argument to a fresh local bound once ahead of the body,
    /// a literal closure substituted where it is used, the returned bindings
    /// to the pattern's names and every other binding to a fresh name.
    #[test]
    fn inlining_renames_a_composite_into_its_call_site() {
        let (receiver, builder) = (Ident::new("count", Span::call_site()), params(&["g"]));
        let (k, f): (Expr, Expr) = (parse_quote!(threshold(3)), parse_quote!(|v: &u64| v * 2));
        let outs = [Some(Ident::new("lo", Span::call_site())), None];
        let stmts = halves()
            .inline(&receiver, &builder[0], &[&k, &f], &outs, 7, |id| {
                id == "count"
            })
            .expect("inlines");
        let text: Vec<String> = stmts.iter().map(|s| quote!(#s).to_string()).collect();
        assert_eq!(
            text,
            [
                "let wf_anon_c7_k = threshold (3) ;",
                "let lo = count . map_filter (move | v : & u64 | (* v , * v < wf_anon_c7_k)) ;",
                "let wf_anon_c7_high = lo . map (| v : & u64 | v * 2) ;",
            ]
        );
    }

    /// The call is checked against the definition where the user wrote it.
    #[test]
    fn inlining_refuses_a_call_that_does_not_fit() {
        let (receiver, builder) = (Ident::new("count", Span::call_site()), params(&["g"]));
        let k: Expr = parse_quote!(3);
        let not_a_stream: Expr = parse_quote!(&nowhere);
        let two = [None, None];
        let refused = |args: &[&Expr], outs: &[Option<Ident>]| {
            let e = halves()
                .inline(&receiver, &builder[0], args, outs, 1, |id| id == "count")
                .map(|_| ())
                .expect_err("refused");
            e.to_string()
        };
        assert!(refused(&[&k], &two).contains("takes 2 argument(s)"));
        assert!(refused(&[&k, &k], &[None]).contains("returns 2 stream(s)"));

        let joined = def(parse_quote! {
            fn joined(a: &Stream<u64>, b: &Stream<u64>) -> Stream<u64> {
                let out = a.join(b, |x: &u64, y: &u64| x + y);
                out
            }
        });
        let e = joined
            .inline(&receiver, &builder[0], &[&not_a_stream], &[None], 1, |id| {
                id == "count"
            })
            .map(|_| ())
            .expect_err("refused");
        assert!(e.to_string().contains("parameter `b` takes `&name`"), "{e}");
    }

    /// A definition that `nitro!` could not inline is refused where it is
    /// written, not at some later call.
    #[test]
    fn a_composite_definition_is_checked_where_it_is_written() {
        let refused = |item: ItemFn| match composite::CompositeDef::new(item) {
            Ok(_) => panic!("accepted"),
            Err(e) => e.to_string(),
        };
        assert!(
            refused(parse_quote! { fn f(k: u64) -> Stream<u64> { let a = k; a } })
                .contains("first parameter is its receiver")
        );
        assert!(
            refused(parse_quote! { fn f(s: &Stream<u64>) -> Stream<u64> { s } })
                .contains("never a parameter")
        );
        assert!(
            refused(parse_quote! {
                fn f(s: &Stream<u64>) -> (Stream<u64>, Stream<u64>) { let a = s.count(); a }
            })
            .contains("declares 2 stream(s) but the tail names 1")
        );
    }

    /// The prepass finds the first composite a graph calls without a
    /// definition — in the graph, or in a definition it has — and the
    /// callback hands the whole input to that composite's shell.
    #[test]
    fn the_prepass_asks_for_each_missing_composite_in_turn() {
        let graph: TokenStream2 = quote! {
            fn g(g: &GraphBuilder) -> Stream<u64> {
                let count = g.ticker(P).count();
                let (a, b) = count.quarters(4);
                let not_a_composite = (1, 2);
                a
            }
        };
        let missing = |known: TokenStream2| {
            syn::parse2::<NitroInput>(quote! { @composites [ #known ] #graph })
                .expect("parses")
                .missing_composite()
                .map(|m| m.to_string())
        };
        assert_eq!(missing(quote! {}).as_deref(), Some("quarters"));
        let quarters = quote! {
            fn quarters(src: &Stream<u64>, k: u64) -> (Stream<u64>, Stream<u64>) {
                let (low, high) = src.halves(k);
                (low, high)
            }
        };
        assert_eq!(missing(quarters.clone()).as_deref(), Some("halves"));
        let halves = quote! {
            fn halves(src: &Stream<u64>, k: u64) -> (Stream<u64>, Stream<u64>) {
                let low = src.map(|v: &u64| *v);
                let high = src.map(|v: &u64| *v);
                (low, high)
            }
        };
        assert_eq!(missing(quote! { #quarters #halves }), None);

        let input = syn::parse2::<NitroInput>(graph.clone()).expect("parses");
        let callback = input.callback(&Ident::new("quarters", Span::call_site()));
        assert!(
            callback
                .to_string()
                .starts_with("__wf_composite_quarters ! { @ nitro quarters [] fn g"),
            "{callback}"
        );
    }

    /// `define` emits the function; the `@nitro` form re-invokes `nitro!`
    /// with the definition appended to what it already had.
    #[test]
    fn composite_expands_to_the_function_or_the_next_pass() {
        let item =
            quote! { fn id(s: &Stream<u64>) -> Stream<u64> { let o = s.map(|v: &u64| *v); o } };
        let expand = |cb: TokenStream2| {
            let input: composite::CompositeInput =
                syn::parse2(quote! { [#cb] #item }).expect("parses");
            composite::expand(input).map(|t| t.to_string())
        };
        assert!(expand(quote!(define)).expect("define").starts_with("fn id"));
        let next = expand(quote!(@nitro id [] fn g() {})).expect("callback");
        let wrong = expand(quote!(@nitro other [] fn g() {})).expect_err("refused");
        assert!(
            wrong.to_string().contains("was asked for `other`"),
            "{wrong}"
        );
        assert!(
            next.starts_with(":: wingfoil :: nitro ! { @ composites [fn id"),
            "{next}"
        );
        assert!(next.ends_with("] fn g () { } }"), "{next}");
        assert!(expand(quote!(frob)).is_err());
    }

    fn wire_pair() -> composite::BuilderDef {
        syn::parse2(quote! {
            builder wire_pair(src: &Stream<u64>, k: u64) {
                other(other: &Stream<u64>) = |g| g.never().map(filler);
                reading(read: F);
                build() => src.pair(other, k);
                build(reading) => src.pair_reading(other, k, read);
            }
        })
        .expect("valid builder face")
    }

    /// A builder chain is rewritten into a binding per plain argument, the
    /// default for each option left out (rooted at the graph's builder), and
    /// one call of the face its `build` arm names, bound to the call site's
    /// pattern.
    #[test]
    fn a_builder_chain_becomes_its_defaults_and_one_face_call() {
        let chain: Expr = parse_quote!(count.wire_pair(threshold(3)).reading(|v: &u64| *v).build());
        let (receiver, face, open, named) =
            composite::builder_chain(&chain).expect("a builder chain");
        assert_eq!(face, "wire_pair");
        let pat: Pat = parse_quote!((a, b));
        let g = Ident::new("g", Span::call_site());
        let stmts = wire_pair()
            .inline(receiver, &g, &open, &named, &pat, 3, |id| id == "count")
            .expect("inlines");
        let text: Vec<String> = stmts.iter().map(|s| quote!(#s).to_string()).collect();
        assert_eq!(
            text,
            [
                "let wf_anon_c3_k = threshold (3) ;",
                // `read` shares its call with `k`, so it is bound, not pasted.
                "let wf_anon_c3_read = | v : & u64 | * v ;",
                "let wf_anon_c3_other = g . never () . map (filler) ;",
                "let (a , b) = count . pair_reading (wf_anon_c3_other , wf_anon_c3_k , wf_anon_c3_read) ;",
            ]
        );
    }

    /// The name is the tell: `.print().build()` typed by habit is not a
    /// builder chain, and keeps `Stream::build`'s advice.
    #[test]
    fn only_a_wire_face_ends_a_builder_chain() {
        let habit: Expr = parse_quote!(g.ticker(P).count().print().build());
        assert!(composite::builder_chain(&habit).is_none());
        let with_args: Expr = parse_quote!(s.wire_pair(1).build(2));
        assert!(composite::builder_chain(&with_args).is_none());
        let refused = syn::parse2::<composite::BuilderDef>(quote! {
            builder pair(src: &Stream<u64>) { build() => src.pair(); }
        })
        .map(|_| ())
        .expect_err("refused");
        assert!(
            refused.to_string().contains("named `wire_<face>`"),
            "{refused}"
        );
    }

    /// A chain the definition cannot mean is refused at the call: an option
    /// it does not have, one named twice, an arm it has none for.
    #[test]
    fn a_builder_chain_that_does_not_fit_is_refused() {
        let g = Ident::new("g", Span::call_site());
        let refused = |chain: Expr| {
            let (receiver, _, open, named) =
                composite::builder_chain(&chain).expect("a builder chain");
            let pat: Pat = parse_quote!(out);
            match wire_pair().inline(receiver, &g, &open, &named, &pat, 1, |id| id == "count") {
                Ok(_) => panic!("accepted"),
                Err(e) => e.to_string(),
            }
        };
        assert!(
            refused(parse_quote!(count.wire_pair(1).frob(&count).build()))
                .contains("no option `.frob(..)`")
        );
        assert!(
            refused(parse_quote!(
                count.wire_pair(1).other(&count).other(&count).build()
            ))
            .contains("named twice")
        );
        assert!(refused(parse_quote!(count.wire_pair().build())).contains("takes 1 argument(s)"));

        let no_plain_arm = syn::parse2::<composite::BuilderDef>(quote! {
            builder wire_x(src: &Stream<u64>) {
                reading(read: F);
                build(reading) => src.x(read);
            }
        })
        .expect("valid");
        let chain: Expr = parse_quote!(count.wire_x().build());
        let (receiver, _, open, named) = composite::builder_chain(&chain).expect("a builder chain");
        let e = no_plain_arm
            .inline(receiver, &g, &open, &named, &parse_quote!(out), 1, |id| {
                id == "count"
            })
            .map(|_| ())
            .expect_err("refused");
        assert!(e.to_string().contains("no `build()` arm"), "{e}");

        let bad_arm = syn::parse2::<composite::BuilderDef>(quote! {
            builder wire_x(src: &Stream<u64>) {
                other(other: &Stream<u64>) = |g| g.never();
                build(other) => src.x(other);
            }
        })
        .map(|_| ())
        .expect_err("refused");
        assert!(
            bad_arm
                .to_string()
                .contains("names no option without a default"),
            "{bad_arm}"
        );
    }

    /// A literal closure is substituted only where it is an op's whole
    /// config; passed to a parameter the body puts in a tuple `Cfg`, it is
    /// bound to a local like any plain argument, so the tuple stays whole.
    #[test]
    fn a_closure_argument_is_substituted_only_where_it_is_the_whole_config() {
        let pos = def(parse_quote! {
            fn pos(src: &Stream<u64>, m: M, f: F) -> Stream<u64> {
                let out = src.position_like(m, f);
                out
            }
        });
        let (receiver, builder) = (Ident::new("s", Span::call_site()), params(&["g"]));
        let (m, f): (Expr, Expr) = (parse_quote!(|i: &u64| *i), parse_quote!(|b: &u64| *b));
        let stmts = pos
            .inline(&receiver, &builder[0], &[&m, &f], &[None], 1, |id| {
                id == "s"
            })
            .expect("inlines");
        let text: Vec<String> = stmts.iter().map(|s| quote!(#s).to_string()).collect();
        assert_eq!(
            text,
            [
                "let wf_anon_c1_m = | i : & u64 | * i ;",
                "let wf_anon_c1_f = | b : & u64 | * b ;",
                "let wf_anon_c1_out = s . position_like (wf_anon_c1_m , wf_anon_c1_f) ;",
            ]
        );
    }

    /// Inlining renames each name once for the whole body, so a binding may
    /// not reuse a parameter's name — a `let` or a closure parameter.
    #[test]
    fn a_composite_body_may_not_rebind_a_parameter() {
        for item in [
            quote! { fn f(src: &Stream<u64>) -> Stream<u64> { let src = src.map(|v: &u64| *v); src } },
            quote! { fn f(src: &Stream<u64>, k: u64) -> Stream<u64> { let o = src.map(|k: &u64| *k); o } },
        ] {
            let item: ItemFn = syn::parse2(item).expect("parses");
            let e = composite::CompositeDef::new(item)
                .map(|_| ())
                .expect_err("refused");
            assert!(e.to_string().contains("rebinds a parameter"), "{e}");
        }
    }

    /// A composite's outputs are the user's names, and the reserved prefix is
    /// refused for them as for any binding.
    #[test]
    fn a_composite_output_may_not_take_the_reserved_prefix() {
        let input: NitroInput = syn::parse2(quote! {
            @composites [
                fn halves(src: &Stream<u64>) -> (Stream<u64>, Stream<u64>) {
                    let low = src.map(|v: &u64| *v);
                    let high = src.map(|v: &u64| *v);
                    (low, high)
                }
            ]
            fn g(g: &GraphBuilder) -> Stream<u64> {
                let count = g.ticker(P).count();
                let (wf_anon_3, b) = count.halves();
                b
            }
        })
        .expect("parses");
        let e = NitroDef::new(input).map(|_| ()).expect_err("refused");
        assert!(e.to_string().contains("reserved `wf_anon_` prefix"), "{e}");
    }

    /// A builder face's definition is its own tokens: listed before another
    /// in `@composites [..]`, it hands on neither the other nor a copy.
    #[test]
    fn a_builder_definition_takes_only_its_own_tokens() {
        let input: NitroInput = syn::parse2(quote! {
            @composites [
                builder wire_pair(src: &Stream<u64>) { build() => src.pair(); }
                fn pair(src: &Stream<u64>) -> (Stream<u64>, Stream<u64>) {
                    let a = src.map(|v: &u64| *v);
                    let b = src.map(|v: &u64| *v);
                    (a, b)
                }
            ]
            fn g(g: &GraphBuilder) -> Stream<u64> { let c = g.ticker(P).count(); c }
        })
        .expect("parses");
        assert_eq!(input.composites.len(), 2);
        let callback = input
            .callback(&Ident::new("next", Span::call_site()))
            .to_string();
        assert_eq!(callback.matches("fn pair").count(), 1, "{callback}");
    }

    /// An arm may not read an option without a default it is not chosen by.
    #[test]
    fn an_arm_may_read_only_the_options_it_is_chosen_by() {
        let e = syn::parse2::<composite::BuilderDef>(quote! {
            builder wire_x(src: &Stream<u64>) {
                reading(read: F);
                build() => src.x(read);
                build(reading) => src.x(read);
            }
        })
        .map(|_| ())
        .expect_err("refused");
        assert!(e.to_string().contains("this arm reads `read`"), "{e}");
    }
}
