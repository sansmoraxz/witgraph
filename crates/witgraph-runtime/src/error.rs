//! What loading a graph's components can fail with ([`LoadError`]),
//! besides the scheduler's [`RuntimeError`].

use witgraph_ir::{ComponentName, ContractId, NodeId, PortName};
use witgraph_sched::RuntimeError;

/// Why a graph could not be loaded: its components, their links and
/// capabilities, or instantiating its islands; or a [`RuntimeError`] (an
/// invalid config, say).
#[derive(Debug, Clone, thiserror::Error, miette::Diagnostic)]
pub enum LoadError {
    /// A component the graph names was not given.
    #[error("no component `{component}` was given")]
    #[diagnostic(code(witgraph::load::missing_wasm))]
    MissingWasm {
        /// The component, by its name in the graph's table.
        component: ComponentName,
    },
    /// A component's bytes are not a valid component, its WIT does not
    /// lower, or it failed to compile on the engine.
    #[error("component `{component}` does not describe a witgraph node: {message}")]
    #[diagnostic(code(witgraph::load::bad_component))]
    BadComponent {
        /// The component whose bytes were rejected.
        component: Box<ContractId>,
        /// What went wrong.
        message: String,
    },
    /// A component's bytes do not target the world the graph runs of it:
    /// other ports or `run` kind, or an import the world does not declare.
    #[error("component `{component}` does not match its contract: {message}")]
    #[diagnostic(code(witgraph::load::contract_mismatch))]
    ContractMismatch {
        /// The component whose bytes were rejected.
        component: Box<ContractId>,
        /// The first difference found.
        message: String,
    },
    /// A [`Link`](witgraph_ir::Link) could not be made: the provider has no
    /// such export, the export does not fit the node's import, or the node
    /// and its providers do not compose.
    #[error("component `{component}` cannot link import `{import}`: {message}")]
    #[diagnostic(code(witgraph::load::bad_link))]
    BadLink {
        /// The node's component.
        component: Box<ContractId>,
        /// The import the link satisfies.
        import: String,
        /// What went wrong.
        message: String,
    },
    /// A node failed to link or instantiate (a missing capability import,
    /// a trapping start function, an island over its memory limit), or
    /// the host failed to make the data of its
    /// island.
    #[error("failed to instantiate node `{node}`: {message}")]
    #[diagnostic(code(witgraph::load::instantiation))]
    Instantiation {
        /// The node whose component could not be instantiated.
        node: NodeId,
        /// The underlying error message.
        message: String,
    },
    /// A node imports a capability the host does not provide
    /// ([`Host::check`](crate::Host::check)). Reported before anything is
    /// linked.
    #[error(
        "node `{node}` imports capability `{capability}`{}, which the host does not provide",
        implements.as_ref().map(|i| format!(" (`{i}`)")).unwrap_or_default()
    )]
    #[diagnostic(code(witgraph::load::missing_capability))]
    MissingCapability {
        /// The node importing it.
        node: NodeId,
        /// The capability, as the node imports it.
        capability: String,
        /// For a labelled import, the interface the label stands for.
        implements: Option<String>,
    },
    /// Several providers could serve a capability a node imports, and
    /// nothing picks one.
    #[error(
        "node `{node}` imports capability `{capability}`{}, which {} could each provide; {}",
        implements.as_ref().map(|i| format!(" (`{i}`)")).unwrap_or_default(),
        providers.iter().map(|p| format!("`{p}`")).collect::<Vec<_>>().join(", "),
        ambiguity_fix(capability, implements.is_some())
    )]
    #[diagnostic(code(witgraph::load::ambiguous_capability))]
    AmbiguousCapability {
        /// The node importing it.
        node: NodeId,
        /// The capability, as the node imports it.
        capability: String,
        /// For a labelled import, the interface the label stands for.
        implements: Option<String>,
        /// The ids of the providers that could serve it.
        providers: Vec<String>,
    },
    /// A handle port carries a resource the host does not share
    /// ([`Host::shares`](crate::Host::shares)): one whose handles cannot
    /// pass from node to node.
    #[error("`{node}.{port}` carries `{resource}`, which the host does not share between nodes")]
    #[diagnostic(code(witgraph::load::not_shareable))]
    NotShareable {
        /// The node.
        node: NodeId,
        /// The handle port.
        port: PortName,
        /// The resource (`interface.resource`).
        resource: String,
    },
    /// A scheduler error: an invalid config, an unknown node, or a graph
    /// the scheduler cannot run.
    #[error(transparent)]
    #[diagnostic(transparent)]
    Runtime(#[from] RuntimeError),
}

/// What resolves an ambiguous capability: renaming its label after one
/// provider, labelling it so (an interface imported by its id), or else
/// keeping only one of the providers.
fn ambiguity_fix(capability: &str, labelled: bool) -> &'static str {
    // Only an interface id has a `/`.
    let by_id = capability.contains('/');
    if labelled {
        "rename the label after one of them"
    } else if by_id {
        "import it under a label naming one of them"
    } else {
        "WIT cannot label it, so register only one of them"
    }
}
