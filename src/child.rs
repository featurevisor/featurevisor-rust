use crate::emitter::Emitter;
use crate::evaluate::{Evaluation, EvaluationType, LiveState};
use crate::events::{
    ContextSetDetails, EventDetails, EventHandler, EventName, StickyFeaturesSetDetails,
};
use crate::instance::{ChildEvaluationState, Featurevisor, OverrideOptions};
use crate::types::{
    Context, EvaluatedFeatures, EvaluatedVariables, StickyFeatures, StickyVariables, VariableValue,
};
use crate::Unsubscribe;
use std::sync::{Arc, Mutex};

fn unsubscribe_parent(shared: &Mutex<Option<Unsubscribe>>) {
    let unsubscribe = shared.lock().ok().and_then(|mut slot| slot.take());
    // Releasing a callback can run captured destructors. Keep both the child
    // and subscription locks out of that call path.
    if let Some(unsubscribe) = unsubscribe {
        unsubscribe();
    }
}

struct ChildInner {
    context: Context,
    sticky_features: Arc<StickyFeatures>,
    sticky_variables: Arc<StickyVariables>,
    emitter: Emitter,
    parent_unsubscribers: Vec<Arc<Mutex<Option<Unsubscribe>>>>,
    closed: bool,
    state_generation: u64,
}

#[derive(Clone)]
/// A child evaluator that inherits datafile and modules from a parent instance.
pub struct FeaturevisorChild {
    parent: Featurevisor,
    inner: Arc<Mutex<ChildInner>>,
}

impl FeaturevisorChild {
    #[cfg(feature = "cli")]
    pub(crate) fn segment_matches(
        &self,
        key: &str,
        fallback: &std::collections::HashMap<String, crate::Segment>,
        context: &Context,
    ) -> Result<bool, String> {
        let (_, features, variables) = self.options();
        self.parent.segment_matches(
            key,
            fallback,
            context,
            Some(self.evaluation_state(features, variables, Some(context))),
        )
    }
    pub(crate) fn new(
        parent: Featurevisor,
        context: Context,
        sticky_features: StickyFeatures,
        sticky_variables: StickyVariables,
    ) -> Self {
        Self {
            parent,
            inner: Arc::new(Mutex::new(ChildInner {
                context,
                sticky_features: Arc::new(sticky_features),
                sticky_variables: Arc::new(sticky_variables),
                emitter: Emitter::default(),
                parent_unsubscribers: Vec::new(),
                closed: false,
                state_generation: 0,
            })),
        }
    }

    fn options(&self) -> (Context, Arc<StickyFeatures>, Arc<StickyVariables>) {
        self.inner
            .lock()
            .map(|inner| {
                (
                    inner.context.clone(),
                    inner.sticky_features.clone(),
                    inner.sticky_variables.clone(),
                )
            })
            .unwrap_or_default()
    }

    fn live_state(&self) -> LiveState {
        let mut parent = self.parent.live_state();
        let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        parent.generation =
            parent.generation.wrapping_mul(0x9e3779b97f4a7c15) ^ inner.state_generation;
        parent.stored_context.extend(inner.context.clone());
        parent.sticky_features = inner.sticky_features.clone();
        parent.sticky_variables = inner.sticky_variables.clone();
        parent
    }

    fn refresh_callback(&self) -> Arc<dyn Fn() -> LiveState + Send + Sync> {
        let child = self.clone();
        Arc::new(move || child.live_state())
    }

    fn evaluation_state(
        &self,
        sticky_features: Arc<StickyFeatures>,
        sticky_variables: Arc<StickyVariables>,
        context: Option<&Context>,
    ) -> ChildEvaluationState {
        ChildEvaluationState {
            sticky_features,
            sticky_variables,
            live: self.refresh_callback(),
            call_context: context.cloned().unwrap_or_default(),
            plain_getter: false,
            bulk: false,
        }
    }

    /// Updates the child context, either merging with or replacing its stored context.
    pub fn set_context(&self, context: Context, replace: bool) {
        let (context, keys, emitter) = {
            let mut inner = match self.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return,
            };
            if inner.closed {
                return;
            }
            // Only a listener reads the changed keys, so only then are they worked out.
            let keys = if inner.emitter.has_listeners(EventName::ContextSet) {
                crate::events::changed_context_keys(&inner.context, &context, !replace)
            } else {
                Vec::new()
            };
            if replace {
                inner.context = context;
            } else {
                inner.context.extend(context);
            }
            inner.state_generation += 1;
            (inner.context.clone(), keys, inner.emitter.clone())
        };
        emitter.emit(
            EventName::ContextSet,
            EventDetails::ContextSet(ContextSetDetails {
                context,
                replaced: replace,
                keys,
            }),
        );
    }
    /// Returns the child context merged with an optional per evaluation context.
    pub fn get_context(&self, context: Option<&Context>) -> Context {
        let (stored, _, _) = self.options();
        let mut merged = stored;
        if let Some(context) = context {
            merged.extend(context.clone());
        }
        self.parent.get_context(Some(&merged))
    }
    /// Updates sticky feature evaluations used by this child.
    pub fn set_sticky_features(&self, sticky: StickyFeatures, replace: bool) {
        let (features, emitter) = {
            let mut inner = match self.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return,
            };
            if inner.closed {
                return;
            }
            if replace {
                inner.sticky_features = Arc::new(sticky);
            } else {
                Arc::make_mut(&mut inner.sticky_features).extend(sticky);
            }
            inner.state_generation += 1;
            (
                inner.sticky_features.keys().cloned().collect(),
                inner.emitter.clone(),
            )
        };
        emitter.emit(
            EventName::StickyFeaturesSet,
            EventDetails::StickyFeaturesSet(StickyFeaturesSetDetails {
                features,
                replaced: replace,
            }),
        );
    }

    /// Updates sticky global variable values used by this child.
    pub fn set_sticky_variables(&self, sticky: StickyVariables, replace: bool) {
        let (variables, emitter) = {
            let mut inner = match self.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return,
            };
            if inner.closed {
                return;
            }
            if replace {
                inner.sticky_variables = Arc::new(sticky);
            } else {
                Arc::make_mut(&mut inner.sticky_variables).extend(sticky);
            }
            inner.state_generation += 1;
            (
                inner.sticky_variables.keys().cloned().collect(),
                inner.emitter.clone(),
            )
        };
        emitter.emit(
            EventName::StickyVariablesSet,
            EventDetails::StickyVariablesSet(crate::events::StickyVariablesSetDetails {
                variables,
                replaced: replace,
            }),
        );
    }

    /// Subscribes to child events and returns an idempotent cleanup function.
    pub fn on(&self, event: EventName, callback: EventHandler) -> Unsubscribe {
        if matches!(
            event,
            EventName::ContextSet | EventName::StickyFeaturesSet | EventName::StickyVariablesSet
        ) {
            let inner = match self.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return Box::new(|| {}),
            };
            if inner.closed {
                drop(inner);
                return Box::new(|| {});
            }
            return inner.emitter.on(event, callback);
        }
        let unsubscribe = self.parent.parent_on(event, callback);
        let shared = Arc::new(Mutex::new(Some(unsubscribe)));
        if let Ok(mut inner) = self.inner.lock() {
            if inner.closed {
                drop(inner);
                unsubscribe_parent(&shared);
                return Box::new(|| {});
            }
            inner.parent_unsubscribers.push(Arc::clone(&shared));
        } else {
            unsubscribe_parent(&shared);
            return Box::new(|| {});
        }
        let child = Arc::downgrade(&self.inner);
        Box::new(move || {
            if let Some(child) = child.upgrade() {
                if let Ok(mut inner) = child.lock() {
                    inner
                        .parent_unsubscribers
                        .retain(|entry| !Arc::ptr_eq(entry, &shared));
                }
            }
            unsubscribe_parent(&shared);
        })
    }

    /// Closes the child and removes its event subscriptions.
    pub fn close(&self) {
        let (unsubscribers, emitter) = {
            let mut inner = match self.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return,
            };
            if inner.closed {
                return;
            }
            inner.closed = true;
            inner.state_generation += 1;
            (
                std::mem::take(&mut inner.parent_unsubscribers),
                inner.emitter.clone(),
            )
        };
        emitter.clear();
        for unsubscribe in unsubscribers {
            unsubscribe_parent(&unsubscribe);
        }
    }

    fn evaluate(
        &self,
        evaluation_type: EvaluationType,
        feature_key: &str,
        variable_key: Option<&str>,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
        plain_getter: bool,
    ) -> Evaluation {
        let (stored, sticky_features, sticky_variables) = self.options();
        let mut merged = stored;
        if let Some(context) = context {
            merged.extend(context.clone());
        }
        let mut child = self.evaluation_state(sticky_features, sticky_variables, context);
        child.plain_getter = plain_getter;
        self.parent.evaluate_child(
            evaluation_type,
            feature_key,
            variable_key,
            Some(&merged),
            options,
            child,
        )
    }
    /// Evaluates a feature as a flag and returns evaluation details.
    pub fn evaluate_flag(&self, feature_key: &str, context: Option<&Context>) -> Evaluation {
        self.evaluate(
            EvaluationType::Flag,
            feature_key,
            None,
            context,
            None,
            false,
        )
    }
    /// Returns whether a feature is enabled for the supplied context.
    pub fn is_enabled(&self, feature_key: &str, context: Option<&Context>) -> bool {
        self.evaluate(EvaluationType::Flag, feature_key, None, context, None, true)
            .enabled
            == Some(true)
    }
    /// Evaluates a feature variation and returns evaluation details.
    pub fn evaluate_variation(
        &self,
        feature_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Evaluation {
        self.evaluate(
            EvaluationType::Variation,
            feature_key,
            None,
            context,
            options,
            false,
        )
    }
    /// Returns the selected variation value, if one is available.
    pub fn get_variation(
        &self,
        feature_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<String> {
        let evaluation = self.evaluate(
            EvaluationType::Variation,
            feature_key,
            None,
            context,
            options,
            true,
        );
        evaluation
            .variation_value
            .or_else(|| evaluation.variation.map(|variation| variation.value))
    }
    /// Evaluates a feature variable and returns evaluation details.
    pub fn evaluate_variable(
        &self,
        feature_key: &str,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Evaluation {
        self.evaluate(
            EvaluationType::Variable,
            feature_key,
            Some(variable_key),
            context,
            options,
            false,
        )
    }
    /// Returns a feature variable value, if one is available.
    pub fn get_variable(
        &self,
        feature_key: &str,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<VariableValue> {
        let (_, sticky_features, sticky_variables) = self.options();
        self.parent.get_variable_with_sticky(
            feature_key,
            variable_key,
            self.get_context(context),
            options,
            self.evaluation_state(sticky_features, sticky_variables, context),
        )
    }
    /// Returns a variable as a boolean when its value has that type.
    pub fn get_variable_boolean(
        &self,
        feature_key: &str,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<bool> {
        match self.get_variable(feature_key, variable_key, context, options)? {
            VariableValue::Boolean(value) => Some(value),
            _ => None,
        }
    }
    /// Returns a variable as a string when its value has that type.
    pub fn get_variable_string(
        &self,
        feature_key: &str,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<String> {
        match self.get_variable(feature_key, variable_key, context, options)? {
            VariableValue::String(value) => Some(value),
            _ => None,
        }
    }
    /// Returns a variable as an integer when its value has that type.
    pub fn get_variable_integer(
        &self,
        feature_key: &str,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<i64> {
        match self.get_variable(feature_key, variable_key, context, options)? {
            VariableValue::Integer(value) => Some(value),
            VariableValue::Double(value) if value.is_finite() && value.fract() == 0.0 => {
                Some(value as i64)
            }
            _ => None,
        }
    }
    /// Returns a variable as a double when its value has that type.
    pub fn get_variable_double(
        &self,
        feature_key: &str,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<f64> {
        match self.get_variable(feature_key, variable_key, context, options)? {
            VariableValue::Integer(value) => Some(value as f64),
            VariableValue::Double(value) if value.is_finite() => Some(value),
            _ => None,
        }
    }
    /// Returns a variable as an array when its value has that type.
    pub fn get_variable_array(
        &self,
        feature_key: &str,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<Vec<VariableValue>> {
        match self.get_variable(feature_key, variable_key, context, options)? {
            VariableValue::Array(value) => Some(value),
            _ => None,
        }
    }
    /// Returns a variable as an object when its value has that type.
    pub fn get_variable_object(
        &self,
        feature_key: &str,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<std::collections::HashMap<String, VariableValue>> {
        match self.get_variable(feature_key, variable_key, context, options)? {
            VariableValue::Object(value) => Some(value),
            _ => None,
        }
    }
    /// Returns a variable value without imposing a more specific Rust type.
    pub fn get_variable_json(
        &self,
        feature_key: &str,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<VariableValue> {
        self.get_variable(feature_key, variable_key, context, options)
    }
    /// Evaluates all requested features, or every feature when no keys are supplied.
    pub fn get_feature_evaluations(
        &self,
        context: Option<&Context>,
        feature_keys: &[String],
        options: Option<&OverrideOptions>,
    ) -> EvaluatedFeatures {
        let (stored, sticky_features, sticky_variables) = self.options();
        let mut merged = stored;
        if let Some(context) = context {
            merged.extend(context.clone());
        }
        self.parent.get_feature_evaluations_with_sticky(
            Some(&merged),
            feature_keys,
            options,
            sticky_features,
            sticky_variables,
        )
    }

    /// Evaluates a global variable and returns evaluation details.
    pub fn evaluate_global_variable(
        &self,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Evaluation {
        self.global_variable_evaluation(variable_key, context, options, false)
    }

    /// A global variable's evaluation, for the application or, `bulk`, for the bulk getter.
    fn global_variable_evaluation(
        &self,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
        bulk: bool,
    ) -> Evaluation {
        let (stored, sticky_features, sticky_variables) = self.options();
        let mut merged = stored;
        if let Some(context) = context {
            merged.extend(context.clone());
        }
        let mut child = self.evaluation_state(sticky_features, sticky_variables, context);
        child.bulk = bulk;
        self.parent.evaluate_global_variable_with_sticky(
            variable_key,
            Some(&merged),
            options,
            child,
        )
    }

    /// Returns a global variable value, if one is available.
    pub fn get_global_variable(
        &self,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<VariableValue> {
        self.global_variable_value(variable_key, context, options, false)
    }

    /// A global variable's value, for the application or, `bulk`, for the bulk getter.
    fn global_variable_value(
        &self,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
        bulk: bool,
    ) -> Option<VariableValue> {
        let evaluation = self.global_variable_evaluation(variable_key, context, options, bulk);
        self.parent.normalized_getter_value(&evaluation)
    }

    /// Returns a global variable as a boolean when its value has that type.
    pub fn get_global_variable_boolean(
        &self,
        key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<bool> {
        match self.get_global_variable(key, context, options)? {
            VariableValue::Boolean(value) => Some(value),
            _ => None,
        }
    }
    /// Returns a global variable as a string when its value has that type.
    pub fn get_global_variable_string(
        &self,
        key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<String> {
        match self.get_global_variable(key, context, options)? {
            VariableValue::String(value) => Some(value),
            _ => None,
        }
    }
    /// Returns a global variable as an integer when its value has that type.
    pub fn get_global_variable_integer(
        &self,
        key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<i64> {
        match self.get_global_variable(key, context, options)? {
            VariableValue::Integer(value) => Some(value),
            VariableValue::Double(value) if value.is_finite() && value.fract() == 0.0 => {
                Some(value as i64)
            }
            _ => None,
        }
    }
    /// Returns a global variable as a double when its value has that type.
    pub fn get_global_variable_double(
        &self,
        key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<f64> {
        match self.get_global_variable(key, context, options)? {
            VariableValue::Integer(value) => Some(value as f64),
            VariableValue::Double(value) if value.is_finite() => Some(value),
            _ => None,
        }
    }
    /// Returns a global variable as an array when its value has that type.
    pub fn get_global_variable_array(
        &self,
        key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<Vec<VariableValue>> {
        match self.get_global_variable(key, context, options)? {
            VariableValue::Array(value) => Some(value),
            _ => None,
        }
    }
    /// Returns a global variable as an object when its value has that type.
    pub fn get_global_variable_object(
        &self,
        key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<std::collections::HashMap<String, VariableValue>> {
        match self.get_global_variable(key, context, options)? {
            VariableValue::Object(value) => Some(value),
            _ => None,
        }
    }
    /// Returns a global variable value without imposing a more specific Rust type.
    pub fn get_global_variable_json(
        &self,
        key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<VariableValue> {
        self.get_global_variable(key, context, options)
    }

    /// Evaluates requested global variables, or every global variable when no keys are supplied.
    pub fn get_global_variable_evaluations(
        &self,
        context: Option<&Context>,
        variable_keys: &[String],
        options: Option<&OverrideOptions>,
    ) -> EvaluatedVariables {
        let keys = if variable_keys.is_empty() {
            self.parent.get_global_variable_keys()
        } else {
            variable_keys.to_vec()
        };
        keys.into_iter()
            .filter_map(|key| {
                self.global_variable_value(&key, context, options, true)
                    .map(|value| (key, value))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{create_featurevisor, FeaturevisorOptions, SpawnOptions};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ReenterOnDrop(FeaturevisorChild, Arc<AtomicUsize>);
    impl Drop for ReenterOnDrop {
        fn drop(&mut self) {
            assert!(self.0.inner.try_lock().is_ok());
            let _ = self.0.get_context(None);
            self.0.close();
            self.1.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn unsubscribed_parent_events_do_not_accumulate_child_bookkeeping() {
        let f = create_featurevisor(FeaturevisorOptions::default());
        let child = f.spawn(Context::new(), SpawnOptions::default());
        for _ in 0..1000 {
            let cleanup = child.on(EventName::DatafileSet, Arc::new(|_| {}));
            assert_eq!(child.inner.lock().unwrap().parent_unsubscribers.len(), 1);
            cleanup();
            assert!(child.inner.lock().unwrap().parent_unsubscribers.is_empty());
        }
        let cleanup = child.on(EventName::DatafileSet, Arc::new(|_| {}));
        let weak = Arc::downgrade(&child.inner);
        child.close();
        drop(child);
        assert!(weak.upgrade().is_none());
        cleanup();
    }

    #[test]
    fn child_callback_destruction_can_reenter_close_and_parent_unsubscribe() {
        for event in [EventName::ContextSet, EventName::DatafileSet] {
            for explicit_close in [false, true] {
                let f = create_featurevisor(FeaturevisorOptions::default());
                let child = f.spawn(Context::new(), SpawnOptions::default());
                let drops = Arc::new(AtomicUsize::new(0));
                let callback = || {
                    let probe = ReenterOnDrop(child.clone(), Arc::clone(&drops));
                    Arc::new(move |_: &EventDetails| {
                        let _ = &probe;
                    }) as EventHandler
                };
                let cleanup = child.on(event, callback());
                if explicit_close {
                    child.close();
                    cleanup();
                } else {
                    cleanup();
                }
                assert_eq!(drops.load(Ordering::SeqCst), 1);
                let _ = child.on(event, callback());
                assert_eq!(drops.load(Ordering::SeqCst), 2);
                assert!(child.inner.lock().unwrap().parent_unsubscribers.is_empty());
            }
        }
    }
}
