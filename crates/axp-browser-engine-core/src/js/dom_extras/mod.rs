//! Additional standard DOM and Window APIs (`matchMedia`, `getComputedStyle`,
//! `className`, `innerHTML`, `style`, `append`, `removeChild`, `firstChild`,
//! `createElementNS`, `setAttributeNS`, `documentElement`, layout metrics, and
//! `console` methods).

mod attributes;
mod element;
mod media_query;
mod node_ops;
mod style;
mod traversal;
mod window;

pub(crate) use attributes::attach_script_accessors;
pub(crate) use element::{attach_extra_element_apis, element_append, element_remove_child};
pub(crate) use media_query::current_media_env;
#[cfg(test)]
pub(crate) use media_query::{notify_media_query_changes, set_viewport_media};
pub(crate) use node_ops::{
    document_create_html_document, document_get_elements_by_class_name,
    document_get_elements_by_tag_name, document_get_head, element_get_content_editable,
    element_is_content_editable, element_set_content_editable,
};
pub(crate) use traversal::el_get_child_nodes;
pub(crate) use window::{
    document_create_element_ns, document_get_document_element, format_console_arg,
    install_console_extras, install_window_extras,
};
