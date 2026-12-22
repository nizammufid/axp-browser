//! `Element.prototype.attributes` (`NamedNodeMap`) implementation.

use std::any::Any;

use ecmar::{EcmaResult, Handle, HostData, JsValue, Vm};

use crate::dom::NodeKind;
use crate::js::dom_bridge::{check_string_limit, with_bridge};
use crate::js::ecmar_rt::{
    alloc_object, arg, arg_str, define_accessor, define_readonly_prop, define_stateless_method,
    dom_exception, get_prop, get_this_data, js_bool, js_null, js_num, js_str, set_prop,
};
use crate::js::element::{ElementHandle, require_live_handle};
use crate::js::iframe::with_doc_dom;
use crate::js::observer::record_attribute_mutation;

const RESERVED_MAP_PROPS: [&str; 5] = [
    "length",
    "item",
    "getNamedItem",
    "removeNamedItem",
    "setNamedItem",
];

/// Attach the `src` and `type` properties, which mirror their attributes, if `obj` is a script.
pub(crate) fn attach_script_accessors(vm: &mut Vm, obj: Handle) -> EcmaResult<()> {
    let handle = require_live_handle(vm, JsValue::from_handle(obj))?;
    let is_script = with_doc_dom(vm, handle.doc_id, |state| {
        state
            .dom
            .get_checked(handle.slot, handle.generation)
            .and_then(|node| node.tag())
            .is_some_and(|tag| tag.eq_ignore_ascii_case("script"))
    })?;
    if !is_script {
        return Ok(());
    }
    for name in ["src", "type"] {
        define_accessor(
            vm,
            obj,
            name,
            Some(Box::new(move |vm, this, _| {
                let handle = require_live_handle(vm, this)?;
                let value = with_doc_dom(vm, handle.doc_id, |state| {
                    state
                        .dom
                        .get_checked(handle.slot, handle.generation)
                        .and_then(|node| node.attr(name))
                        .unwrap_or_default()
                        .to_owned()
                })?;
                js_str(vm, &value)
            })),
            Some(Box::new(move |vm, this, args| {
                let handle = require_live_handle(vm, this)?;
                let max_bytes = with_bridge(vm, |state| state.limits.max_string_bytes)?;
                let value = arg_str(vm, args, 0);
                check_string_limit(&value, max_bytes, name)?;
                with_doc_dom(vm, handle.doc_id, |state| {
                    if let Some(node) = state.dom.get_mut(handle.slot)
                        && node.generation == handle.generation
                    {
                        node.set_attr(name, value);
                        state.dom_mutated = true;
                    }
                })?;
                Ok(JsValue::undefined())
            })),
        )?;
    }
    Ok(())
}

struct NamedNodeMapData {
    owner: Option<ElementHandle>,
    owner_val: JsValue,
    len: usize,
}

impl HostData for NamedNodeMapData {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn trace(&self, visitor: &mut dyn FnMut(JsValue)) {
        visitor(self.owner_val);
    }
}

/// Implementation of the `Element.prototype.attributes` getter returning a `NamedNodeMap`.
pub(crate) fn element_get_attributes(
    vm: &mut Vm,
    this: JsValue,
    _args: &[JsValue],
) -> EcmaResult<JsValue> {
    let handle = require_live_handle(vm, this)?;
    let attrs = with_doc_dom(vm, handle.doc_id, |state| {
        if handle.slot == state.dom.document_slot() {
            return None;
        }
        let node = state.dom.get_checked(handle.slot, handle.generation)?;
        if !matches!(node.kind, NodeKind::Element { .. }) {
            return None;
        }
        Some(node.attrs.clone())
    })?;
    let (owner, entries) = match attrs {
        Some(list) => (Some(handle), list),
        None => (None, Vec::new()),
    };
    build_named_node_map(vm, owner, this, &entries)
}

fn build_named_node_map(
    vm: &mut Vm,
    owner: Option<ElementHandle>,
    owner_val: JsValue,
    attrs: &[(String, String)],
) -> EcmaResult<JsValue> {
    let map = alloc_object(vm)?;
    define_readonly_prop(vm, map, "length", js_num(attrs.len() as f64))?;
    for (idx, (name, value)) in attrs.iter().enumerate() {
        let attr_val = alloc_attr_object(vm, name, value, owner_val)?;
        let idx_key = idx.to_string();
        set_prop(vm, map, &idx_key, attr_val)?;
        if !RESERVED_MAP_PROPS.contains(&name.as_str()) {
            set_prop(vm, map, name, attr_val)?;
        }
    }
    define_stateless_method(vm, map, "item", named_node_map_item)?;
    define_stateless_method(vm, map, "getNamedItem", named_node_map_get_named_item)?;
    define_stateless_method(vm, map, "removeNamedItem", named_node_map_remove_named_item)?;
    vm.set_host_data(
        map,
        Box::new(NamedNodeMapData {
            owner,
            owner_val,
            len: attrs.len(),
        }),
    )?;
    Ok(JsValue::from_handle(map))
}

fn alloc_attr_object(
    vm: &mut Vm,
    name: &str,
    value: &str,
    owner_val: JsValue,
) -> EcmaResult<JsValue> {
    let attr = alloc_object(vm)?;
    let name_val = js_str(vm, name)?;
    let value_val = js_str(vm, value)?;
    set_prop(vm, attr, "name", name_val)?;
    set_prop(vm, attr, "localName", name_val)?;
    set_prop(vm, attr, "nodeName", name_val)?;
    set_prop(vm, attr, "value", value_val)?;
    set_prop(vm, attr, "nodeValue", value_val)?;
    set_prop(vm, attr, "textContent", value_val)?;
    set_prop(vm, attr, "nodeType", js_num(2.0))?;
    set_prop(vm, attr, "specified", js_bool(true))?;
    set_prop(vm, attr, "ownerElement", owner_val)?;
    Ok(JsValue::from_handle(attr))
}

fn find_attr_in_map(
    vm: &mut Vm,
    map: Handle,
    len: usize,
    target: &str,
) -> EcmaResult<Option<JsValue>> {
    for idx in 0..len {
        let idx_key = idx.to_string();
        let entry = get_prop(vm, map, &idx_key)?;
        if let Some(attr_obj) = entry.as_handle() {
            let name_val = get_prop(vm, attr_obj, "name")?;
            if vm.format_value(name_val) == target {
                return Ok(Some(entry));
            }
        }
    }
    Ok(None)
}

fn named_node_map_item(vm: &mut Vm, this: JsValue, args: &[JsValue]) -> EcmaResult<JsValue> {
    let Some(map) = this.as_handle() else {
        return Ok(js_null());
    };
    let len = get_this_data::<NamedNodeMapData>(vm, this)
        .map(|d| d.len)
        .unwrap_or(0);
    let num = vm.to_number(arg(args, 0));
    if !num.is_finite() || num < 0.0 {
        return Ok(js_null());
    }
    let idx = num as usize;
    if idx >= len {
        return Ok(js_null());
    }
    let idx_key = idx.to_string();
    let val = get_prop(vm, map, &idx_key)?;
    if val.is_undefined() {
        Ok(js_null())
    } else {
        Ok(val)
    }
}

fn named_node_map_get_named_item(
    vm: &mut Vm,
    this: JsValue,
    args: &[JsValue],
) -> EcmaResult<JsValue> {
    let Some(map) = this.as_handle() else {
        return Ok(js_null());
    };
    let len = get_this_data::<NamedNodeMapData>(vm, this)
        .map(|d| d.len)
        .unwrap_or(0);
    let target = arg_str(vm, args, 0);
    Ok(find_attr_in_map(vm, map, len, &target)?.unwrap_or_else(js_null))
}

fn named_node_map_remove_named_item(
    vm: &mut Vm,
    this: JsValue,
    args: &[JsValue],
) -> EcmaResult<JsValue> {
    let name = arg_str(vm, args, 0);
    let max_bytes = with_bridge(vm, |state| state.limits.max_string_bytes)?;
    check_string_limit(&name, max_bytes, "attribute name")?;
    let (owner, owner_val, len) = match get_this_data::<NamedNodeMapData>(vm, this) {
        Some(data) => (data.owner.clone(), data.owner_val, data.len),
        None => {
            return Err(dom_exception(
                "NotFoundError",
                "attribute not found on this element",
            ));
        }
    };
    let Some(handle) = owner else {
        return Err(dom_exception(
            "NotFoundError",
            "attribute not found on this element",
        ));
    };
    let cached_attr = match this.as_handle() {
        Some(map) => find_attr_in_map(vm, map, len, &name)?,
        None => None,
    };
    let removed_value = with_doc_dom(vm, handle.doc_id, |state| {
        if handle.slot == state.dom.document_slot() {
            return Err("cannot remove attribute on document node");
        }
        if let Some(node) = state.dom.get_mut(handle.slot)
            && node.generation == handle.generation
            && let Some(prev) = node.attr(&name).map(str::to_owned)
            && node.remove_attr(&name)
        {
            state.dom_mutated = true;
            return Ok(Some(prev));
        }
        Ok(None)
    })?
    .map_err(|msg| dom_exception("HierarchyRequestError", msg))?;
    let Some(value) = removed_value else {
        return Err(dom_exception(
            "NotFoundError",
            "attribute not found on this element",
        ));
    };
    record_attribute_mutation(vm, handle, &name);
    match cached_attr {
        Some(attr) => Ok(attr),
        None => alloc_attr_object(vm, &name, &value, owner_val),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use crate::dom::parse_html_chunked;
    use crate::js::backend::JsLimits;
    use crate::js::realm::FrameJsRealm;

    #[test]
    fn script_src_and_type_properties_set_the_attributes() {
        let mut dom =
            parse_html_chunked(r#"<!doctype html><html><body><p id="out"></p></body></html>"#);
        let mut realm = FrameJsRealm::new(1);
        realm
            .eval_script(
                &mut dom,
                r#"
                const s = document.createElement("script");
                const before = s.src;
                s.src = "/late.js";
                s.type = "module";
                document.getElementById("out").textContent =
                    [before, s.getAttribute("src"), s.src, s.getAttribute("type"), s.type].join("|");
                "#,
                JsLimits::default(),
                None,
                None,
                &HashMap::new(),
            )
            .expect("script must run");
        let out = dom
            .iter_slots()
            .find(|slot| slot.attr("id") == Some("out"))
            .map(|slot| dom.text_content(slot.slot_index))
            .unwrap_or_default();
        assert_eq!(out, "|/late.js|/late.js|module|module");
    }
}
