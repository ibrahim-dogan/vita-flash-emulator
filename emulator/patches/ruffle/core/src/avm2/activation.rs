//! Activation frames

use crate::avm2::array::ArrayStorage;
use crate::avm2::class::Class;
use crate::avm2::domain::Domain;
use crate::avm2::e4x::{escape_attribute_value, escape_element_value};
use crate::avm2::error::{
    make_error_1065, make_error_1127, make_error_1506, make_null_or_undefined_error, type_error,
    verify_error,
};
use crate::avm2::function::FunctionArgs;
use crate::avm2::method::{Method, MethodKind, NativeMethodImpl, ResolvedParamConfig};
use crate::avm2::object::{
    ArrayObject, ByteArrayObject, ClassObject, FunctionObject, NamespaceObject, ScriptObject,
    XmlListObject,
};
use crate::avm2::object::{Object, TObject};
use crate::avm2::op::{LookupSwitch, Op};
use crate::avm2::property::Property;
use crate::avm2::scope::{search_scope_stack, Scope, ScopeChain};
use crate::avm2::script::{Script, TranslationUnit};
use crate::avm2::stack::StackFrame;
use crate::avm2::value::Value;
use crate::avm2::Multiname;
use crate::avm2::Namespace;
use crate::avm2::{Avm2, Error};
use crate::context::UpdateContext;
use crate::string::{AvmAtom, AvmString, HasStringContext, StringContext};
use crate::tag_utils::SwfMovie;
use gc_arena::Gc;
use ruffle_macros::istr;
use std::cmp::{min, Ordering};
use std::sync::Arc;
use swf::avm2::types::MethodFlags as AbcMethodFlags;

use super::error::make_mismatch_error;

/// Represents a single activation of a given AVM2 function or keyframe.
pub struct Activation<'a, 'gc: 'a> {
    /// The number of locals this method uses.
    num_locals: usize,

    /// This represents the outer scope of the method that is executing.
    ///
    /// The outer scope gives an activation access to the "outer world", including
    /// the current Domain.
    outer: ScopeChain<'gc>,

    /// The domain of the original AS3 caller.
    ///
    /// This is intended exclusively for builtin methods to access the domain of the
    /// bytecode method that called it.
    ///
    /// If this activation was not made for a builtin method, this will be the
    /// current domain instead.
    caller_domain: Option<Domain<'gc>>,

    /// The movie that called this builtin method.
    /// This is intended to be used only for builtin methods- if this activation's method
    /// is a bytecode method, the movie will instead be the movie that the bytecode method came from.
    caller_movie: CallerMovie<'gc>,

    /// The superclass of the class that yielded the currently executing method.
    ///
    /// This is used to maintain continuity when multiple methods supercall
    /// into one another. For example, if a class method supercalls a
    /// grandparent class's method, then this value will be the grandparent's
    /// class object. Then, if we supercall again, we look up supermethods from
    /// the great-grandparent class, preventing us from accidentally calling
    /// the same method again.
    ///
    /// This will not be available outside of method, setter, or getter calls.
    bound_superclass_object: Option<ClassObject<'gc>>,

    /// The stack frame.
    stack: StackFrame<'a, 'gc>,

    /// The index where the scope frame starts.
    scope_depth: usize,

    /// In avmplus, some behavior differs slightly depending on whether the JIT
    /// or the interpreter is used. Most methods are executed in "JIT mode", but
    /// in some cases "interpreter mode" is used instead: for example, script
    /// initializers always execute in "interpreter mode". We keep track of
    /// whether the current method would be interpreted or JITted in this flag.
    /// See `MethodData.is_interpreted` for more information.
    is_interpreter: bool,

    pub context: &'a mut UpdateContext<'gc>,
}

impl<'gc> HasStringContext<'gc> for Activation<'_, 'gc> {
    #[inline(always)]
    fn strings_ref(&self) -> &StringContext<'gc> {
        &self.context.strings
    }
}

impl<'a, 'gc> Activation<'a, 'gc> {
    /// Convenience method to retrieve the current GC context. Note that explicitly writing
    /// `self.context.gc_context` can be sometimes necessary to satisfy the borrow checker.
    #[inline(always)]
    pub fn gc(&self) -> &'gc gc_arena::Mutation<'gc> {
        self.context.gc()
    }

    #[inline(always)]
    pub fn strings(&mut self) -> &mut StringContext<'gc> {
        &mut self.context.strings
    }

    /// Construct an activation that does not represent any particular scope.
    ///
    /// This exists primarily for non-AVM2 related manipulations of the
    /// interpreter environment that require an activation. For example,
    /// loading traits into an object, or running tests.
    ///
    /// It is a logic error to attempt to run AVM2 code in a nothing
    /// `Activation`.
    #[cfg_attr(feature = "rv_outline", inline(never))]
    pub fn from_nothing(context: &'a mut UpdateContext<'gc>) -> Self {
        Self {
            num_locals: 0,
            outer: ScopeChain::new(context.avm2.stage_domain),
            caller_domain: None,
            caller_movie: CallerMovie::None,
            bound_superclass_object: None,
            stack: StackFrame::empty(),
            scope_depth: context.avm2.scope_stack.len(),
            is_interpreter: false,
            context,
        }
    }

    /// Like `from_nothing`, but with a specified domain.
    ///
    /// This should be used when you actually need to run AVM2 code, but
    /// don't have a particular scope to run it in. For example, this is
    /// used to run frame scripts for AVM2 movies.
    ///
    /// The 'Domain' should come from the SwfMovie associated with whatever
    /// action you're performing. When running frame scripts, this is the
    /// `SwfMovie` associated with the `MovieClip` being processed.
    pub fn from_domain(context: &'a mut UpdateContext<'gc>, domain: Domain<'gc>) -> Self {
        Self {
            num_locals: 0,
            outer: ScopeChain::new(context.avm2.stage_domain),
            caller_domain: Some(domain),
            caller_movie: CallerMovie::None,
            bound_superclass_object: None,
            stack: StackFrame::empty(),
            scope_depth: context.avm2.scope_stack.len(),
            is_interpreter: false,
            context,
        }
    }

    /// Finds an object on either the current or outer scope of this activation by definition.
    pub fn find_definition(
        &mut self,
        name: &Multiname<'gc>,
    ) -> Result<Option<Value<'gc>>, Error<'gc>> {
        let outer_scope = self.outer;

        if let Some(obj) = search_scope_stack(self, name, outer_scope.is_empty()) {
            Ok(Some(obj))
        } else if let Some(obj) = outer_scope.find(name, self)? {
            Ok(Some(obj))
        } else {
            let global = self.global_scope();

            if global
                .as_object()
                .is_some_and(|o| o.base().has_own_dynamic_property(name))
            {
                Ok(Some(global))
            } else {
                Ok(None)
            }
        }
    }

    /// Statically resolve all of the parameters for a native method.
    ///
    /// This function makes no attempt to enforce a given method's parameter
    /// count limits or to package variadic arguments.
    ///
    /// The returned list of parameters will be coerced to the stated types in
    /// the signature, with missing parameters filled in with defaults.
    pub fn resolve_parameters(
        &mut self,
        method: Method<'gc>,
        user_arguments: FunctionArgs<'_, 'gc>,
        signature: &[ResolvedParamConfig<'gc>],
    ) -> Result<Vec<Value<'gc>>, Error<'gc>> {
        let mut arguments_list = Vec::new();
        for (arg, param_config) in user_arguments.iter().zip(signature.iter()) {
            let coerced_arg = if let Some(param_class) = param_config.param_type {
                arg.coerce_to_type(self, param_class)?
            } else {
                arg
            };

            arguments_list.push(coerced_arg);
        }

        match user_arguments.len().cmp(&signature.len()) {
            Ordering::Greater => {
                let user_arguments = &user_arguments.to_slice();
                // Variadic parameters exist, just push them into the list
                arguments_list.extend_from_slice(&user_arguments[signature.len()..])
            }
            Ordering::Less => {
                // Apply remaining default parameters
                for param_config in signature[user_arguments.len()..].iter() {
                    let arg = if let Some(default_value) = &param_config.default_value {
                        *default_value
                    } else {
                        return Err(Error::avm_error(make_mismatch_error(
                            self,
                            method,
                            user_arguments.len(),
                        )?));
                    };

                    let coerced_arg = if let Some(param_class) = param_config.param_type {
                        arg.coerce_to_type(self, param_class)?
                    } else {
                        arg
                    };

                    arguments_list.push(coerced_arg);
                }
            }
            _ => {}
        }

        Ok(arguments_list)
    }

    /// Create an `arguments` or `rest` object for a given method. This function
    /// expects the rest of the arguments to already be on the AVM stack.
    #[inline(never)]
    fn create_varargs_object(
        &mut self,
        method: Method<'gc>,
        signature: &[ResolvedParamConfig<'gc>],
        user_arguments: FunctionArgs<'_, 'gc>,
        callee: Option<FunctionObject<'gc>>,
    ) -> ArrayObject<'gc> {
        let mut all_arguments = Vec::new();

        // Unfortunately we need to allocate now: we need to put all the
        // arguments we just processed into a Vec, so `arguments` or `rest`
        // can put them into an ArrayObject. The missing argument check
        // in `init_from_method` ensures that we have at least `signature.len()`
        // arguments on the stack right now.
        for i in 0..signature.len() {
            let arg = self.stack.peek(signature.len() - i - 1);
            all_arguments.push(arg);
        }

        // We put all the non-variadic arguments into the Vec, but there
        // could have been more passed to the function. Add them now.
        for i in signature.len()..user_arguments.len() {
            let arg = user_arguments.get_at(i);
            all_arguments.push(arg);
        }

        let args_array = if method.method().flags.contains(AbcMethodFlags::NEED_REST) {
            if let Some(rest_args) = all_arguments.get(signature.len()..) {
                ArrayStorage::from_args(rest_args)
            } else {
                ArrayStorage::new(0)
            }
        } else if method
            .method()
            .flags
            .contains(AbcMethodFlags::NEED_ARGUMENTS)
        {
            ArrayStorage::from_args(&all_arguments[..user_arguments.len()])
        } else {
            unreachable!();
        };

        let args_object = ArrayObject::from_storage(self, args_array);

        if method
            .method()
            .flags
            .contains(AbcMethodFlags::NEED_ARGUMENTS)
        {
            let string_callee = istr!(self, "callee");
            let callee = callee
                .expect("Should have a callee if the method is NEED_ARGUMENTS")
                .into();

            args_object.set_dynamic_property(string_callee, callee, self.gc());
            args_object.set_local_property_is_enumerable(self.gc(), string_callee, false);
        }

        args_object
    }

    /// Construct an activation for the execution of a particular bytecode
    /// method.
    /// NOTE: this is intended to be used immediately after from_nothing(),
    /// as a more efficient replacement for direct `Activation::from_method()`
    #[cfg_attr(feature = "rv_outline", inline(never))]
    #[expect(clippy::too_many_arguments)]
    pub fn init_from_method(
        &mut self,
        method: Method<'gc>,
        outer: ScopeChain<'gc>,
        this: Value<'gc>,
        user_arguments: FunctionArgs<'_, 'gc>,
        stack_frame: StackFrame<'a, 'gc>,
        bound_superclass_object: Option<ClassObject<'gc>>,
        callee: Option<FunctionObject<'gc>>,
    ) -> Result<(), Error<'gc>> {
        let body = method
            .body()
            .expect("Cannot execute non-native method without body");

        let num_locals = body.num_locals as usize;
        let has_rest_or_args = method.is_variadic();

        if let Some(bound_class) = method.bound_class() {
            debug_assert!(this.is_of_type(bound_class));
        }

        self.num_locals = num_locals;
        self.outer = outer;
        self.caller_domain = Some(outer.domain());
        self.caller_movie = CallerMovie::Unit(method.translation_unit());
        self.bound_superclass_object = bound_superclass_object;
        self.stack = stack_frame;
        self.scope_depth = self.context.avm2.scope_stack.len();
        self.is_interpreter = method.is_interpreted();

        // Resolve parameters and return type
        method.resolve_info(self)?;

        // Everything is now setup for the verifier to run
        method.verify(self)?;

        let signature = method.resolved_param_config();

        if user_arguments.len() > signature.len() && !has_rest_or_args && !method.is_unchecked() {
            return Err(Error::avm_error(make_mismatch_error(
                self,
                method,
                user_arguments.len(),
            )?));
        }

        // Create locals
        self.push_stack(this);

        // Statically verify all non-variadic, provided parameters.
        let static_arg_count = min(user_arguments.len(), signature.len());
        for (i, param_config) in signature.iter().enumerate().take(static_arg_count) {
            let arg = user_arguments.get_at(i);

            let coerced_arg = if let Some(param_class) = param_config.param_type {
                arg.coerce_to_type(self, param_class)?
            } else {
                arg
            };

            self.push_stack(coerced_arg);
        }

        // Now add missing arguments
        if user_arguments.len() < signature.len() {
            // Apply remaining default parameters
            for param_config in signature[user_arguments.len()..].iter() {
                let arg = if let Some(default_value) = &param_config.default_value {
                    *default_value
                } else if method.is_unchecked() {
                    Value::Undefined
                } else {
                    return Err(Error::avm_error(make_mismatch_error(
                        self,
                        method,
                        user_arguments.len(),
                    )?));
                };

                let coerced_arg = if let Some(param_class) = param_config.param_type {
                    arg.coerce_to_type(self, param_class)?
                } else {
                    arg
                };

                self.push_stack(coerced_arg);
            }
        }

        // Finally, handle variadic arguments
        if has_rest_or_args {
            let args_object = self.create_varargs_object(method, signature, user_arguments, callee);

            self.push_stack(args_object);
        }

        // `Stack::get_stack_frame` already initializes all values on the frame
        // to undefined, so we just have to increase the stack pointer
        self.reset_stack();

        Ok(())
    }

    /// Construct an activation for the execution of a builtin method.
    ///
    /// It is a logic error to attempt to execute builtins within the same
    /// activation as the method or script that called them. You must use this
    /// function to construct a new activation for the builtin so that it can
    /// properly supercall.
    pub fn from_builtin(
        context: &'a mut UpdateContext<'gc>,
        bound_superclass_object: Option<ClassObject<'gc>>,
        outer: ScopeChain<'gc>,
        caller_domain: Option<Domain<'gc>>,
        caller_movie: CallerMovie<'gc>,
    ) -> Self {
        Self {
            num_locals: 0,
            outer,
            caller_domain,
            caller_movie,
            bound_superclass_object,
            stack: StackFrame::empty(),
            scope_depth: context.avm2.scope_stack.len(),
            is_interpreter: false,
            context,
        }
    }

    /// Call the superclass's instance initializer.
    ///
    /// This method may panic if called with a Null or Undefined receiver.
    fn super_init(
        &mut self,
        receiver: Value<'gc>,
        args: FunctionArgs<'_, 'gc>,
    ) -> Result<Value<'gc>, Error<'gc>> {
        let bound_superclass_object = self
            .bound_superclass_object
            .expect("Superclass object is required to run super_init");

        bound_superclass_object.call_init(receiver, args, self)
    }

    /// Retrieve a local register.
    pub fn local_register(&mut self, id: u32) -> Value<'gc> {
        // Verification guarantees that this points to a local register
        self.stack.value_at(id as usize)
    }

    /// Set a local register.
    pub fn set_local_register(&mut self, id: u32, value: impl Into<Value<'gc>>) {
        // Verification guarantees that this is valid
        self.stack.set_value_at(id as usize, value.into());
    }

    /// Returns whether this Activation is running in "interpreter mode" as
    /// opposed to "JIT mode". Note that these modes do not actually correspond
    /// to whether the method is being interpreted or JITted.
    pub fn is_interpreter(&self) -> bool {
        self.is_interpreter
    }

    /// Retrieve the outer scope of this activation
    pub fn outer(&self) -> ScopeChain<'gc> {
        self.outer
    }

    /// Sets the outer scope of this activation
    pub fn set_outer(&mut self, new_outer: ScopeChain<'gc>) {
        self.outer = new_outer;
    }

    /// Creates a new ScopeChain by chaining the current state of this
    /// activation's scope stack with the outer scope.
    pub fn create_scopechain(&self) -> ScopeChain<'gc> {
        self.outer.chain(self.gc(), self.scope_frame())
    }

    /// Returns the domain of the original AS3 caller. This will be `None`
    /// if this activation was constructed with `from_nothing`
    pub fn caller_domain(&self) -> Option<Domain<'gc>> {
        self.caller_domain
    }

    /// Returns the movie of the original AS3 caller. This will be `None`
    /// if this activation was constructed with `from_nothing`
    pub fn caller_movie(&self) -> Option<Arc<SwfMovie>> {
        match &self.caller_movie {
            CallerMovie::None => None,
            CallerMovie::Unit(unit) => Some(unit.movie()),
            CallerMovie::Movie(movie) => Some(movie.clone()),
        }
    }

    /// The caller's movie as `from_builtin` takes it, without touching the `Arc`.
    pub(crate) fn caller_movie_handle(&self) -> CallerMovie<'gc> {
        self.caller_movie.clone()
    }

    /// Like `caller_movie()`, but returns the root movie if `caller_movie`
    /// is `None`. This matches what FP does in most cases.
    pub fn caller_movie_or_root(&self) -> Arc<SwfMovie> {
        self.caller_movie().unwrap_or(self.context.root_swf.clone())
    }

    /// Returns the global scope of this activation.
    ///
    /// The global scope refers to scope at the bottom of the
    /// outer scope. If the outer scope is empty, we use the bottom
    /// of the current scope stack instead.
    ///
    /// The verifier guarantees that there is always a global scope
    /// when this function is called.
    pub fn global_scope(&self) -> Value<'gc> {
        let outer_scope = self.outer;
        outer_scope
            .get(0)
            .unwrap_or_else(|| self.scope_frame()[0])
            .values()
    }

    pub fn avm2(&mut self) -> &mut Avm2<'gc> {
        self.context.avm2
    }

    pub fn scope_frame(&self) -> &[Scope<'gc>] {
        &self.context.avm2.scope_stack[self.scope_depth..]
    }

    /// Pushes a value onto the operand stack.
    #[inline(always)]
    pub fn push_stack(&self, value: impl Into<Value<'gc>>) {
        self.stack.push(value.into());
    }

    /// Pops a value off the operand stack.
    #[inline(always)]
    #[must_use]
    pub fn pop_stack(&self) -> Value<'gc> {
        self.stack.pop()
    }

    /// Pops multiple values off the operand stack.
    #[inline]
    #[must_use]
    pub fn pop_stack_args(&self, arg_count: u32) -> Vec<Value<'gc>> {
        self.stack.pop_args(arg_count)
    }

    /// Pushes a scope onto the scope stack.
    #[inline]
    pub fn push_scope(&mut self, scope: Scope<'gc>) {
        self.avm2().push_scope(scope);
    }

    /// Pops a scope off of the scope stack.
    #[inline]
    pub fn pop_scope(&mut self) {
        self.avm2().pop_scope();
    }

    /// Cleans up after this Activation. This removes stack and local entries,
    /// and clears the scope stack. This method must be called after an Activation
    /// created with `Activation::init_from_activation` or `Activation::from_script`
    /// is finished executing.
    ///
    /// This function should take `mut self` instead of `&mut self`, but that
    /// results in worse codegen (the entire Activation is moved).
    #[cfg_attr(feature = "rv_outline", inline(never))]
    pub fn cleanup(&mut self) {
        self.clear_scope();

        let stack = self.context.avm2.stack;
        stack.dispose_stack_frame(self.stack.take());
    }

    /// Clears the operand stack used by this activation.
    ///
    /// This is called `reset_stack` because it sets the stack pointer to the
    /// first stack entry, which also makes it useful for initializing the stack.
    #[inline]
    fn reset_stack(&self) {
        // This sets the stack pointer to the first stack entry, which is right
        // after all the entries for local registers
        self.stack.set_stack_pointer(self.num_locals);
    }

    /// Clears the scope stack used by this activation.
    #[inline]
    fn clear_scope(&mut self) {
        let scope_depth = self.scope_depth;
        self.avm2().scope_stack.truncate(scope_depth);
    }

    /// Get the superclass of the class that defined the currently-executing
    /// method, if it exists.
    ///
    /// If the currently-executing method is not part of a class, then this
    /// returns `None`.
    pub fn bound_superclass_object(&self) -> Option<ClassObject<'gc>> {
        self.bound_superclass_object
    }

    pub fn run_actions(&mut self, method: Method<'gc>) -> Result<Value<'gc>, Error<'gc>> {
        // The method must be verified at this point

        self.timeout_check()?;
        self.run_actions_from(method, 0)
    }

    /// RuffleVita: interprets `method` from op `ip` on. The JIT continues
    /// here when compiled code can't.
    #[cfg_attr(not(target_arch = "arm"), inline(always))]
    pub(crate) fn run_actions_from(&mut self, method: Method<'gc>, start: usize) -> Result<Value<'gc>, Error<'gc>> {
        let verified_info = method.get_verified_info();
        let opcodes = verified_info.parsed_code.as_slice();

        // RuffleVita: AVM2 profiling marks are a build option (`rv_prof_ops`):
        // even these per-call stores cost 1% on call-heavy AS3.
        #[cfg(feature = "rv_prof_ops")]
        let _zone = crate::rv_prof::zone(crate::rv_prof::Zone::Avm2Code);
        #[cfg(feature = "rv_prof_ops")]
        let _function = crate::rv_prof::enter_function(method.prof_id());

        #[cfg(feature = "rv_opstats")]
        crate::avm2::opstats::break_sequence();

        let mut ip = start;

        // RuffleVita: taken branches go to `offset`; backward ones count
        // towards the script timeout.
        macro_rules! jump {
            ($taken:expr, $offset:expr) => {{
                if $taken {
                    let target = $offset;
                    if target < ip {
                        self.timeout_check()?;
                    }
                    ip = target;
                }
                continue;
            }};
        }
        macro_rules! fused_jump {
            ($taken:expr, $offset:expr) => {
                match $taken {
                    Ok(taken) => jump!(taken, $offset),
                    Err(error) => Err(error),
                }
            };
        }

        loop {
            let op = &opcodes[ip];
            ip += 1;
            #[cfg(feature = "rv_prof_ops")]
            crate::rv_prof::avm2_op(std::intrinsics::discriminant_value(op) as u8, op);
            #[cfg(feature = "rv_opstats")]
            crate::avm2::opstats::record(op);
            avm_debug!(self.avm2(), "Opcode: {op:?}");

            let result = match op {
                Op::PushDouble { value } => self.op_push_double(*value),
                Op::PushFalse => self.op_push_false(),
                Op::PushInt { value } => self.op_push_int(*value),
                Op::PushNamespace { namespace } => self.op_push_namespace(*namespace),
                Op::PushNull => self.op_push_null(),
                Op::PushShort { value } => self.op_push_short(*value),
                Op::PushString { string } => self.op_push_string(*string),
                Op::PushTrue => self.op_push_true(),
                Op::PushUint { value } => self.op_push_uint(*value),
                Op::PushUndefined => self.op_push_undefined(),
                Op::Pop => self.op_pop(),
                Op::Dup => self.op_dup(),
                Op::GetLocal { index } => self.op_get_local(*index),
                Op::GetLocalSlot { index, slot } => self.op_get_local_slot(*index, *slot),
                Op::GetLocal2 { first, second } => {
                    let (a, b) = (self.local_register(*first), self.local_register(*second));
                    self.push_stack(a);
                    self.push_stack(b);
                    Ok(())
                }
                Op::SetLocalGetLocal { set, get } => {
                    let value = self.pop_stack();
                    self.set_local_register(*set, value);
                    let value = self.local_register(*get);
                    self.push_stack(value);
                    Ok(())
                }
                Op::SetLocal { index } => self.op_set_local(*index),
                Op::StoreLocal { index } => self.op_store_local(*index),
                Op::Kill { index } => self.op_kill(*index),
                Op::Call { num_args } => self.op_call(*num_args),
                Op::CallMethod {
                    index,
                    num_args,
                    push_return_value,
                } => self.op_call_method(*index, *num_args, *push_return_value),
                Op::CallNative {
                    method,
                    num_args,
                    push_return_value,
                } => self.op_call_native(*method, *num_args, *push_return_value),
                Op::CallProperty {
                    multiname,
                    num_args,
                } => self.op_call_property(*multiname, *num_args),
                Op::CallPropLex {
                    multiname,
                    num_args,
                } => self.op_call_prop_lex(*multiname, *num_args),
                Op::CallPropVoid {
                    multiname,
                    num_args,
                } => self.op_call_prop_void(*multiname, *num_args),
                Op::CallStatic { method, num_args } => self.op_call_static(*method, *num_args),
                Op::CallSuper {
                    multiname,
                    num_args,
                } => self.op_call_super(*multiname, *num_args),
                Op::GetPropertyStatic { multiname } => self.op_get_property_static(*multiname),
                Op::GetPropertyFast { multiname } => self.op_get_property_fast(*multiname),
                Op::GetPropertySlow { multiname } => self.op_get_property_slow(*multiname),
                Op::SetPropertyStatic { multiname } => self.op_set_property_static(*multiname),
                Op::SetPropertyFast { multiname } => self.op_set_property_fast(*multiname),
                Op::SetPropertySlow { multiname } => self.op_set_property_slow(*multiname),
                Op::InitProperty { multiname } => self.op_init_property(*multiname),
                Op::DeleteProperty { multiname } => self.op_delete_property(*multiname),
                Op::GetSuper { multiname } => self.op_get_super(*multiname),
                Op::SetSuper { multiname } => self.op_set_super(*multiname),
                Op::In => self.op_in(),
                Op::PushScope => self.op_push_scope(),
                Op::NewCatch { index } => self.op_newcatch(method, *index),
                Op::PushWith => self.op_push_with(),
                Op::PopScope => self.op_pop_scope(),
                Op::GetOuterScope { index } => self.op_get_outer_scope(*index),
                Op::GetScopeObject { index } => self.op_get_scope_object(*index),
                Op::FindDef { multiname } => self.op_find_def(*multiname),
                Op::FindProperty { multiname } => self.op_find_property(*multiname),
                Op::FindPropStrict { multiname } => self.op_find_prop_strict(*multiname),
                Op::GetScriptGlobals { script } => self.op_get_script_globals(*script),
                Op::GetDescendants { multiname } => self.op_get_descendants(*multiname),
                Op::GetSlot { index } => self.op_get_slot(*index),
                Op::SetSlot { index } => self.op_set_slot(*index),
                Op::SetSlotNoCoerce { index } => self.op_set_slot_no_coerce(*index),
                Op::SetGlobalSlot { index } => self.op_set_global_slot(*index),
                Op::Construct { num_args } => self.op_construct(*num_args),
                Op::ConstructProp {
                    multiname,
                    num_args,
                } => self.op_construct_prop(*multiname, *num_args),
                Op::ConstructSlot { index, num_args } => self.op_construct_slot(*index, *num_args),
                Op::ConstructSuper { num_args } => self.op_construct_super(*num_args),
                Op::NewActivation { activation_class } => self.op_new_activation(*activation_class),
                Op::NewObject { num_args } => self.op_new_object(*num_args),
                Op::NewFunction { method } => self.op_new_function(*method),
                Op::NewClass { class } => self.op_new_class(*class),
                Op::ApplyType { num_types } => self.op_apply_type(*num_types),
                Op::NewArray { num_args } => self.op_new_array(*num_args),
                Op::CoerceA => Ok(()),
                Op::CoerceB => self.op_coerce_b(),
                Op::CoerceD => self.op_coerce_d(),
                Op::CoerceDSwapPop => self.op_coerce_d_swap_pop(),
                Op::CoerceI => self.op_coerce_i(),
                Op::CoerceISwapPop => self.op_coerce_i_swap_pop(),
                Op::CoerceO => self.op_coerce_o(),
                Op::CoerceS => self.op_coerce_s(),
                Op::CoerceU => self.op_coerce_u(),
                Op::CoerceUSwapPop => self.op_coerce_u_swap_pop(),
                Op::ConvertO => self.op_convert_o(),
                Op::ConvertS => self.op_convert_s(),
                Op::Add => self.op_add(),
                Op::AddI => self.op_add_i(),
                Op::BitAnd => self.op_bitand(),
                Op::BitNot => self.op_bitnot(),
                Op::BitOr => self.op_bitor(),
                Op::BitXor => self.op_bitxor(),
                Op::DecLocal { index } => self.op_declocal(*index),
                Op::DecLocalI { index } => self.op_declocal_i(*index),
                Op::Decrement => self.op_decrement(),
                Op::DecrementI => self.op_decrement_i(),
                Op::Divide => self.op_divide(),
                Op::IncLocal { index } => self.op_inclocal(*index),
                Op::IncLocalI { index } => self.op_inclocal_i(*index),
                Op::Increment => self.op_increment(),
                Op::IncrementI => self.op_increment_i(),
                Op::LShift => self.op_lshift(),
                Op::Modulo => self.op_modulo(),
                Op::Multiply => self.op_multiply(),
                Op::MultiplyI => self.op_multiply_i(),
                Op::Negate => self.op_negate(),
                Op::NegateI => self.op_negate_i(),
                Op::RShift => self.op_rshift(),
                Op::Subtract => self.op_subtract(),
                Op::SubtractI => self.op_subtract_i(),
                Op::Swap => self.op_swap(),
                Op::URShift => self.op_urshift(),
                Op::StrictEquals => self.op_strict_equals(),
                Op::Equals => self.op_equals(),
                Op::GreaterEquals => self.op_greater_equals(),
                Op::GreaterThan => self.op_greater_than(),
                Op::LessEquals => self.op_less_equals(),
                Op::LessThan => self.op_less_than(),
                Op::Nop => Ok(()),
                Op::Not => self.op_not(),
                Op::HasNext => self.op_has_next(),
                Op::HasNext2 {
                    object_register,
                    index_register,
                } => self.op_has_next_2(*object_register, *index_register),
                Op::NextName => self.op_next_name(),
                Op::NextValue => self.op_next_value(),
                Op::IsType { class } => self.op_is_type(*class),
                Op::IsTypeLate => self.op_is_type_late(),
                Op::AsType { class } => self.op_as_type(*class),
                Op::AsTypeLate => self.op_as_type_late(),
                Op::InstanceOf => self.op_instance_of(),
                Op::Debug {
                    is_local_register,
                    register_name,
                    register,
                } => self.op_debug(*is_local_register, *register_name, *register),
                Op::DebugFile { file_name } => self.op_debug_file(*file_name),
                Op::DebugLine { line_num } => self.op_debug_line(*line_num),
                Op::Bkpt => self.op_bkpt(),
                Op::BkptLine { line_num } => self.op_bkpt_line(*line_num),
                Op::Timestamp => self.op_timestamp(),
                Op::TypeOf => self.op_type_of(),
                Op::Dxns { .. } => self.op_dxns(),
                Op::DxnsLate => self.op_dxns_late(),
                Op::EscXAttr => self.op_esc_xattr(),
                Op::EscXElem => self.op_esc_elem(),
                Op::Coerce { class } => self.op_coerce(*class),
                Op::CoerceSwapPop { class } => self.op_coerce_swap_pop(*class),
                Op::CheckFilter => self.op_check_filter(),
                Op::Si8 => self.op_si8(),
                Op::Si16 => self.op_si16(),
                Op::Si32 => self.op_si32(),
                Op::Sf32 => self.op_sf32(),
                Op::Sf64 => self.op_sf64(),
                Op::Li8 => self.op_li8(),
                Op::Li16 => self.op_li16(),
                Op::Li32 => self.op_li32(),
                Op::Lf32 => self.op_lf32(),
                Op::Lf64 => self.op_lf64(),
                Op::Sxi1 => self.op_sxi1(),
                Op::Sxi8 => self.op_sxi8(),
                Op::Sxi16 => self.op_sxi16(),
                Op::Throw => self.op_throw(),

                // Branch ops
                //
                // RuffleVita: only backward branches can loop, so only they
                // count towards the script timeout.
                Op::Jump { offset } => {
                    jump!(true, *offset)
                }
                Op::IfTrue { offset } => {
                    jump!(self.check_if_true(), *offset)
                }
                Op::IfFalse { offset } => {
                    jump!(!self.check_if_true(), *offset)
                }
                Op::PopJump { offset } => {
                    let _ = self.pop_stack();
                    jump!(true, *offset)
                }
                Op::IfLt { offset } => {
                    fused_jump!(self.fused_lt(false).map(|r| r == Some(true)), *offset)
                }
                Op::IfNotLt { offset } => {
                    fused_jump!(self.fused_lt(false).map(|r| r != Some(true)), *offset)
                }
                Op::IfGe { offset } => {
                    fused_jump!(self.fused_lt(false).map(|r| r == Some(false)), *offset)
                }
                Op::IfNotGe { offset } => {
                    fused_jump!(self.fused_lt(false).map(|r| r != Some(false)), *offset)
                }
                Op::IfGt { offset } => {
                    fused_jump!(self.fused_lt(true).map(|r| r == Some(true)), *offset)
                }
                Op::IfNotGt { offset } => {
                    fused_jump!(self.fused_lt(true).map(|r| r != Some(true)), *offset)
                }
                Op::IfLe { offset } => {
                    fused_jump!(self.fused_lt(true).map(|r| r == Some(false)), *offset)
                }
                Op::IfNotLe { offset } => {
                    fused_jump!(self.fused_lt(true).map(|r| r != Some(false)), *offset)
                }
                Op::IfEq { offset } => {
                    fused_jump!(self.fused_eq(), *offset)
                }
                Op::IfNotEq { offset } => {
                    fused_jump!(self.fused_eq().map(|r| !r), *offset)
                }
                Op::IfStrictEq { offset } => {
                    let (value1, value2) = self.stack.pop2();
                    jump!(value1.strict_eq(&value2), *offset)
                }
                Op::IfNotStrictEq { offset } => {
                    let (value1, value2) = self.stack.pop2();
                    jump!(!value1.strict_eq(&value2), *offset)
                }
                Op::LookupSwitch(lookup_switch) => {
                    self.timeout_check()?;

                    ip = self.lookup_switch(lookup_switch);

                    continue;
                }

                // Return ops
                Op::ReturnValue { return_type } => {
                    let coerce_result = self.return_value(*return_type);
                    match coerce_result {
                        Ok(value) => return Ok(value),
                        Err(error) => Err(error),
                    }
                }
                Op::ReturnVoid { return_type } => {
                    return Ok(self.return_void(*return_type));
                }
            };

            if let Err(error) = result {
                ip = self.handle_err(method, ip, error)?;
            }
        }
    }

    /// If a local exception handler exists for the error, use it to handle
    /// the error. Otherwise pass the error down the stack.
    fn handle_err(
        &mut self,
        method: Method<'gc>,
        ip: usize,
        error: Error<'gc>,
    ) -> Result<usize, Error<'gc>> {
        let error = if let Some(error) = error.as_avm_error() {
            error
        } else {
            return Err(error);
        };

        let verified_info = method.get_verified_info();
        let exception_list = &verified_info.exceptions;

        let last_ip = ip - 1;
        for e in exception_list {
            if last_ip >= e.from_offset && last_ip < e.to_offset {
                let matches = if let Some(target_class) = e.target_class {
                    // This ensures null and undefined don't match
                    error.is_of_type(target_class)
                } else {
                    // A typeless catch block (i.e. `catch(err:*) { ... }`) will
                    // always match.
                    true
                };

                if matches {
                    #[cfg(feature = "avm_debug")]
                    tracing::info!(target: "avm_caught", "Caught exception: {:?}", Error::avm_error(error));

                    self.reset_stack();
                    self.push_stack(error);

                    self.clear_scope();
                    return Ok(e.target_offset);
                }
            }
        }

        Err(Error::avm_error(error))
    }

    #[inline(always)]
    fn timeout_check(&mut self) -> Result<(), Error<'gc>> {
        *self.context.actions_since_timeout_check += 1;
        if *self.context.actions_since_timeout_check >= 10000 {
            *self.context.actions_since_timeout_check = 0;
            if self.context.update_start.elapsed() >= self.context.max_execution_duration {
                return Err(
                    "A script in this movie has taken too long to execute and has been terminated."
                        .into(),
                );
            }
        }
        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_push_double(&mut self, value: f64) -> Result<(), Error<'gc>> {
        self.push_stack(value);
        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_push_false(&mut self) -> Result<(), Error<'gc>> {
        self.push_stack(false);
        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_push_int(&mut self, value: i32) -> Result<(), Error<'gc>> {
        self.push_stack(value);
        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_push_namespace(&mut self, namespace: Namespace<'gc>) -> Result<(), Error<'gc>> {
        let ns_object = NamespaceObject::from_namespace(self, namespace);

        self.push_stack(ns_object);
        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_push_null(&mut self) -> Result<(), Error<'gc>> {
        self.push_stack(Value::Null);
        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_push_short(&mut self, value: i16) -> Result<(), Error<'gc>> {
        self.push_stack(value);
        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_push_string(&mut self, string: AvmAtom<'gc>) -> Result<(), Error<'gc>> {
        self.push_stack(string);
        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_push_true(&mut self) -> Result<(), Error<'gc>> {
        self.push_stack(true);
        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_push_uint(&mut self, value: u32) -> Result<(), Error<'gc>> {
        self.push_stack(value);
        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_push_undefined(&mut self) -> Result<(), Error<'gc>> {
        self.push_stack(Value::Undefined);
        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_pop(&mut self) -> Result<(), Error<'gc>> {
        let _ = self.pop_stack();

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_dup(&mut self) -> Result<(), Error<'gc>> {
        let value = self.stack.peek(0);
        self.push_stack(value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_get_local(&mut self, register_index: u32) -> Result<(), Error<'gc>> {
        let value = self.local_register(register_index);
        self.push_stack(value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_set_local(&mut self, register_index: u32) -> Result<(), Error<'gc>> {
        let value = self.pop_stack();

        self.set_local_register(register_index, value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_store_local(&mut self, register_index: u32) -> Result<(), Error<'gc>> {
        let value = self.stack.peek(0);

        self.set_local_register(register_index, value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_kill(&mut self, register_index: u32) -> Result<(), Error<'gc>> {
        self.set_local_register(register_index, Value::Undefined);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_call(&mut self, arg_count: u32) -> Result<(), Error<'gc>> {
        let args = self.stack.get_args(arg_count as usize);
        let receiver = self.pop_stack();
        let function = self.pop_stack();

        let value = function.call(self, receiver, args)?;

        self.push_stack(value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_call_method(
        &mut self,
        index: u32,
        arg_count: u32,
        push_return_value: bool,
    ) -> Result<(), Error<'gc>> {
        // The entire implementation of VTable assumes that
        // call_method is never encountered in user code. (see the long comment there)
        // This was also the conclusion from analysing avmplus behavior - they
        // unconditionally VerifyError upon noticing it.

        // However, the optimizer can still generate it.

        let args = self.stack.get_args(arg_count as usize);
        let receiver = self.pop_stack();
        if matches!(receiver, Value::Null | Value::Undefined) {
            self.rv_null_receiver(receiver, None)?;
            if push_return_value {
                self.push_stack(Value::Undefined);
            }
            return Ok(());
        }

        let value = receiver.call_method_with_args(index, args, self)?;

        if push_return_value {
            self.push_stack(value);
        }

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_call_native(
        &mut self,
        method: NativeMethodImpl,
        num_args: u32,
        push_return_value: bool,
    ) -> Result<(), Error<'gc>> {
        let mut args_buf = [Value::Undefined; 2];
        let args = &mut args_buf[..num_args as usize];
        for arg in args.iter_mut().rev() {
            *arg = self.pop_stack();
        }

        let receiver = self.pop_stack();
        if matches!(receiver, Value::Null | Value::Undefined) {
            self.rv_null_receiver(receiver, None)?;
            if push_return_value {
                self.push_stack(Value::Undefined);
            }
            return Ok(());
        }

        let value = method(self, receiver, args).expect("FastCall methods should not return Err");

        if push_return_value {
            self.push_stack(value);
        }

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_call_property(
        &mut self,
        multiname: Gc<'gc, Multiname<'gc>>,
        arg_count: u32,
    ) -> Result<(), Error<'gc>> {
        let value = self.call_property_of_stack(multiname, arg_count)?;
        self.push_stack(value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_call_prop_lex(
        &mut self,
        multiname: Gc<'gc, Multiname<'gc>>,
        arg_count: u32,
    ) -> Result<(), Error<'gc>> {
        let args = self.stack.get_args(arg_count as usize);
        let multiname = multiname.fill_with_runtime_params(self)?;
        let receiver = self.pop_stack();
        if matches!(receiver, Value::Null | Value::Undefined) {
            self.rv_null_receiver(receiver, Some(&multiname))?;
            self.push_stack(Value::Undefined);
            return Ok(());
        }
        let function = receiver.get_property(&multiname, self)?;
        let value = function.call(self, Value::Null, args)?;

        self.push_stack(value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_call_prop_void(
        &mut self,
        multiname: Gc<'gc, Multiname<'gc>>,
        arg_count: u32,
    ) -> Result<(), Error<'gc>> {
        self.call_property_of_stack(multiname, arg_count)?;

        Ok(())
    }

    /// RuffleVita: what `CallProperty` and `CallPropVoid` share.
    #[inline(always)]
    fn call_property_of_stack(
        &mut self,
        multiname: Gc<'gc, Multiname<'gc>>,
        arg_count: u32,
    ) -> Result<Value<'gc>, Error<'gc>> {
        let args = self.stack.get_args(arg_count as usize);
        if multiname.has_lazy_component() {
            let multiname = multiname.fill_with_runtime_params(self)?;
            let receiver = self.pop_stack();
            if matches!(receiver, Value::Null | Value::Undefined) {
                self.rv_null_receiver(receiver, Some(&multiname))?;
                return Ok(Value::Undefined);
            }
            return receiver.call_property(&multiname, args, self);
        }

        let receiver = self.pop_stack();
        if matches!(receiver, Value::Null | Value::Undefined) {
            self.rv_null_receiver(receiver, Some(&multiname))?;
            return Ok(Value::Undefined);
        }
        let found = self.find_trait(receiver, multiname);
        receiver.call_property_as(&multiname, found, args, self)
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_call_static(&mut self, method: Method<'gc>, arg_count: u32) -> Result<(), Error<'gc>> {
        let args = self.stack.get_args(arg_count as usize);
        let receiver = self.pop_stack();

        // Ensure receiver is of the correct type
        let bound_class = method
            .bound_class()
            .expect("Verifier ensures callstatic methods are classbound");
        let receiver = receiver.coerce_to_type(self, bound_class)?;

        // TODO: What scope should the function be executed with?
        let scope = self.create_scopechain();

        let function = FunctionObject::from_method(self, method, scope, None, None);
        let value = function.call(self, receiver, args)?;

        self.push_stack(value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_call_super(
        &mut self,
        multiname: Gc<'gc, Multiname<'gc>>,
        arg_count: u32,
    ) -> Result<(), Error<'gc>> {
        let args = self.stack.get_args(arg_count as usize);
        let multiname = multiname.fill_with_runtime_params(self)?;

        let bound_superclass_object = self
            .bound_superclass_object()
            .expect("Expected a superclass when running callsuper");

        // Ensure the receiver is of the correct type
        let receiver = self
            .pop_stack()
            .coerce_to_type(self, bound_superclass_object.inner_class_definition())?;

        let receiver = receiver
            .null_check(self, Some(&multiname))?
            .as_object()
            .expect("Super ops should not appear in primitive functions");

        let value = bound_superclass_object.call_super(&multiname, receiver, args, self)?;

        self.push_stack(value);

        Ok(())
    }

    fn return_value(&mut self, return_type: Option<Class<'gc>>) -> Result<Value<'gc>, Error<'gc>> {
        let return_value = self.pop_stack();

        if let Some(return_type) = return_type {
            return_value.coerce_to_type(self, return_type)
        } else {
            Ok(return_value)
        }
    }

    fn return_void(&mut self, return_type: Option<Class<'gc>>) -> Value<'gc> {
        // Manual coerce_to_type

        if let Some(return_type) = return_type {
            if return_type.is_builtin_void() {
                Value::Undefined
            } else if return_type.is_builtin_numeric() {
                0.into()
            } else if return_type.is_builtin_boolean() {
                false.into()
            } else {
                Value::Null
            }
        } else {
            Value::Undefined
        }
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_get_property_static(
        &mut self,
        multiname: Gc<'gc, Multiname<'gc>>,
    ) -> Result<(), Error<'gc>> {
        // default path for static names
        let object = self.pop_stack();
        if matches!(object, Value::Null | Value::Undefined) {
            self.rv_null_receiver(object, Some(&multiname))?;
            self.push_stack(Value::Undefined);
            return Ok(());
        }

        let found = self.find_trait(object, multiname);
        let value = object.get_property_as(&multiname, found, self)?;
        self.push_stack(value);

        Ok(())
    }

    /// RuffleVita: what a name without runtime parts means on `object`, which
    /// is neither null nor undefined.
    #[inline(always)]
    fn find_trait(&mut self, object: Value<'gc>, multiname: Gc<'gc, Multiname<'gc>>) -> Option<Property> {
        let vtable = object.vtable(self);
        let traits = std::ptr::from_ref(vtable.resolved_traits()) as usize;
        let name = Gc::as_ptr(multiname) as usize;
        self.avm2().trait_cache.get(traits, name, || vtable.get_trait(&multiname))
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_get_property_fast(
        &mut self,
        multiname: Gc<'gc, Multiname<'gc>>,
    ) -> Result<(), Error<'gc>> {
        // (fast) side path for dictionary/array-likes

        // `MultinameL` is the only form of multiname that allows fast-path
        // or alternate-path lookups based on the local name *value*,
        // rather than it's string representation.

        let name_value = self.stack.peek(0);
        let object_value = self.stack.peek(1);

        if let Value::Object(object) = object_value {
            match name_value {
                Value::Integer(_) | Value::Number(_) => {
                    if let Some(index) = name_value.try_as_index() {
                        if let Some(value) = object.get_index_property(index) {
                            let _ = self.pop_stack();
                            let _ = self.pop_stack();
                            self.push_stack(value);

                            return Ok(());
                        }
                        // RuffleVita: an element that isn't there.
                        if let Object::ArrayObject(array) = object {
                            if multiname.valid_dynamic_name() && !array.base().is_sealed() {
                                let value = array.base().inherited_index(index as u32).unwrap_or(Value::Undefined);
                                let _ = self.pop_stack();
                                let _ = self.pop_stack();
                                self.push_stack(value);
                                return Ok(());
                            }
                        }
                    }
                }
                Value::Object(name_object) => {
                    if let Some(dictionary) = object.as_dictionary_object() {
                        let _ = self.pop_stack();
                        let _ = self.pop_stack();
                        let value = dictionary.get_property_by_object(name_object);
                        self.push_stack(value);

                        return Ok(());
                    }
                }
                _ => {}
            }
        }

        // If it wasn't actually a fast-path access, fall back to the slow version
        self.op_get_property_slow(multiname)
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_get_property_slow(
        &mut self,
        multiname: Gc<'gc, Multiname<'gc>>,
    ) -> Result<(), Error<'gc>> {
        // main path for dynamic names
        let multiname = multiname.fill_with_runtime_params(self)?;
        let object = self.pop_stack();
        if matches!(object, Value::Null | Value::Undefined) {
            self.rv_null_receiver(object, Some(&multiname))?;
            self.push_stack(Value::Undefined);
            return Ok(());
        }

        let value = object.get_property(&multiname, self)?;
        self.push_stack(value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_set_property_static(
        &mut self,
        multiname: Gc<'gc, Multiname<'gc>>,
    ) -> Result<(), Error<'gc>> {
        // default path for static names

        let value = self.pop_stack();

        let object = self.pop_stack();
        if matches!(object, Value::Null | Value::Undefined) {
            self.rv_null_receiver(object, Some(&multiname))?;
            return Ok(());
        }

        let found = self.find_trait(object, multiname);
        object.set_property_as(&multiname, found, value, self)?;

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_set_property_fast(
        &mut self,
        multiname: Gc<'gc, Multiname<'gc>>,
    ) -> Result<(), Error<'gc>> {
        // side path for dictionary/arrays

        let value = self.stack.peek(0);

        // `MultinameL` is the only form of multiname that allows fast-path
        // or alternate-path lookups based on the local name *value*,
        // rather than it's string representation.

        let name_value = self.stack.peek(1);
        let object_value = self.stack.peek(2);

        if let Value::Object(object) = object_value {
            match name_value {
                Value::Integer(_) | Value::Number(_) => {
                    if let Some(index) = name_value.try_as_index() {
                        if let Some(result) = object.set_index_property(self, index, value) {
                            let _ = self.pop_stack();
                            let _ = self.pop_stack();
                            let _ = self.pop_stack();

                            return result;
                        }
                    }
                }
                Value::Object(name_object) => {
                    if let Some(dictionary) = object.as_dictionary_object() {
                        let _ = self.pop_stack();
                        let _ = self.pop_stack();
                        let _ = self.pop_stack();
                        dictionary.set_property_by_object(name_object, value, self.gc());

                        return Ok(());
                    }
                }
                _ => {}
            }
        }

        // If it wasn't actually a fast-path access, fall back to the slow version
        self.op_set_property_slow(multiname)
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_set_property_slow(
        &mut self,
        multiname: Gc<'gc, Multiname<'gc>>,
    ) -> Result<(), Error<'gc>> {
        // main path for dynamic names

        let value = self.pop_stack();

        let multiname = multiname.fill_with_runtime_params(self)?;
        let object = self.pop_stack();
        if matches!(object, Value::Null | Value::Undefined) {
            self.rv_null_receiver(object, Some(&multiname))?;
            return Ok(());
        }

        object.set_property(&multiname, value, self)?;

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_init_property(&mut self, multiname: Gc<'gc, Multiname<'gc>>) -> Result<(), Error<'gc>> {
        let value = self.pop_stack();

        let multiname = multiname.fill_with_runtime_params(self)?;

        let object = self.pop_stack().null_check(self, Some(&multiname))?;

        object.init_property(&multiname, value, self)?;

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_delete_property(&mut self, multiname: Gc<'gc, Multiname<'gc>>) -> Result<(), Error<'gc>> {
        // default path for static names
        if !multiname.has_lazy_component() {
            let object = self.pop_stack().null_check(self, Some(&multiname))?;

            let did_delete = object.delete_property(self, &multiname)?;
            self.push_stack(did_delete);

            return Ok(());
        }

        // side path for dictionary/arrays (TODO)
        if multiname.has_lazy_name() && !multiname.has_lazy_ns() {
            // `MultinameL` is the only form of multiname that allows fast-path
            // or alternate-path lookups based on the local name *value*,
            // rather than it's string representation.

            let name_value = self.stack.peek(0);
            let object = self.stack.peek(1);
            if let Some(name_object) = name_value.as_object() {
                if let Some(dictionary) = object.as_object().and_then(|o| o.as_dictionary_object())
                {
                    let _ = self.pop_stack();
                    let _ = self.pop_stack();
                    dictionary.delete_property_by_object(name_object, self.gc());

                    self.push_stack(true);
                    return Ok(());
                }
            }
        }

        // main path for dynamic names
        if multiname.has_lazy_name() {
            let name_value = self.stack.peek(0);
            if matches!(name_value, Value::Object(Object::XmlListObject(_))) {
                // ECMA-357 11.3.1 The delete Operator
                // If the type of the operand is XMLList, then a TypeError exception is thrown.
                return Err(Error::avm_error(type_error(
                    self,
                    "Error #1119: Delete operator is not supported with operand of type XMLList.",
                    1119,
                )?));
            }
        }
        let multiname = multiname.fill_with_runtime_params(self)?;
        let object = self.pop_stack().null_check(self, Some(&multiname))?;

        let did_delete = object.delete_property(self, &multiname)?;

        self.push_stack(did_delete);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_get_super(&mut self, multiname: Gc<'gc, Multiname<'gc>>) -> Result<(), Error<'gc>> {
        let multiname = multiname.fill_with_runtime_params(self)?;

        let bound_superclass_object = self
            .bound_superclass_object()
            .expect("Expected a superclass when running callsuper");

        // Ensure the receiver is of the correct type
        let receiver = self
            .pop_stack()
            .coerce_to_type(self, bound_superclass_object.inner_class_definition())?;

        let receiver = receiver
            .null_check(self, Some(&multiname))?
            .as_object()
            .expect("Super ops should not appear in primitive functions");

        let value = bound_superclass_object.get_super(&multiname, receiver, self)?;

        self.push_stack(value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_set_super(&mut self, multiname: Gc<'gc, Multiname<'gc>>) -> Result<(), Error<'gc>> {
        let value = self.pop_stack();
        let multiname = multiname.fill_with_runtime_params(self)?;

        let bound_superclass_object = self
            .bound_superclass_object()
            .expect("Expected a superclass when running callsuper");

        // Ensure the receiver is of the correct type
        let receiver = self
            .pop_stack()
            .coerce_to_type(self, bound_superclass_object.inner_class_definition())?;

        let receiver = receiver
            .null_check(self, Some(&multiname))?
            .as_object()
            .expect("Super ops should not appear in primitive functions");

        bound_superclass_object.set_super(&multiname, value, receiver, self)?;

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_in(&mut self) -> Result<(), Error<'gc>> {
        let value = self.pop_stack().null_check(self, None)?;
        let name_value = self.pop_stack();

        let has_prop = match value {
            Value::Object(obj) => {
                if let Some(dictionary) = obj.as_dictionary_object() {
                    if let Some(name_object) = name_value.as_object() {
                        self.push_stack(dictionary.has_property_by_object(name_object));

                        return Ok(());
                    }
                }

                let name = name_value.coerce_to_string(self)?;
                let multiname = Multiname::new(self.avm2().find_public_namespace(), name);

                obj.has_property_via_in(self, &multiname)?
            }
            _ => {
                let name = name_value.coerce_to_string(self)?;
                let multiname = Multiname::new(self.avm2().find_public_namespace(), name);

                if value.has_trait(self, &multiname) {
                    true
                } else if let Some(proto) = value.proto(self) {
                    proto.has_property(&multiname)
                } else {
                    // This condition can't be met, since `Value::proto` always
                    // returns `Some` for primitives)
                    unreachable!()
                }
            }
        };

        self.push_stack(has_prop);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_newcatch(&mut self, method: Method<'gc>, index: usize) -> Result<(), Error<'gc>> {
        // TODO can we store the catch class in the op?
        let verified_info = method.get_verified_info();
        let exception_list = &verified_info.exceptions;

        let catch_class = &exception_list[index].catch_class;

        let so = if let Some(catch_class) = catch_class {
            // Catch objects don't have prototypes, and we can give it the
            // Class's vtable because the only trait on the vtable is a single
            // const-slot.
            ScriptObject::custom_object(self.gc(), *catch_class, None, catch_class.vtable())
        } else {
            // for `finally` scopes, FP just creates a normal object.
            ScriptObject::new_object(self)
        };

        self.push_stack(so);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_push_scope(&mut self) -> Result<(), Error<'gc>> {
        let object = self.pop_stack().null_check(self, None)?;
        self.push_scope(Scope::new(object));

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_push_with(&mut self) -> Result<(), Error<'gc>> {
        let object = self.pop_stack().null_check(self, None)?;
        self.push_scope(Scope::new_with(object));

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_pop_scope(&mut self) -> Result<(), Error<'gc>> {
        self.pop_scope();

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_get_outer_scope(&mut self, index: usize) -> Result<(), Error<'gc>> {
        // Verifier ensures that this points to a valid outer scope

        let scope = self.outer.get_unchecked(index);

        self.push_stack(scope.values());

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_get_scope_object(&mut self, index: usize) -> Result<(), Error<'gc>> {
        // Verifier ensures that this points to a valid local scope

        let scope = self.scope_frame()[index];

        self.push_stack(scope.values());

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_find_def(&mut self, multiname: Gc<'gc, Multiname<'gc>>) -> Result<(), Error<'gc>> {
        // Verifier ensures that multiname is non-lazy

        avm_debug!(self.avm2(), "Resolving {:?}", *multiname);
        let (_, script) = self.domain().find_defining_script(self, &multiname)?;
        let obj = script.globals(self.context)?;
        self.push_stack(obj);
        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_find_property(&mut self, multiname: Gc<'gc, Multiname<'gc>>) -> Result<(), Error<'gc>> {
        avm_debug!(self.context.avm2, "Resolving {:?}", *multiname);

        let multiname = multiname.fill_with_runtime_params(self)?;
        let result = self
            .find_definition(&multiname)?
            .unwrap_or_else(|| self.global_scope());

        self.push_stack(result);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_find_prop_strict(
        &mut self,
        multiname: Gc<'gc, Multiname<'gc>>,
    ) -> Result<(), Error<'gc>> {
        avm_debug!(self.context.avm2, "Resolving {:?}", *multiname);

        let multiname = multiname.fill_with_runtime_params(self)?;
        let result = self
            .find_definition(&multiname)?
            .ok_or_else(|| make_error_1065(self, &multiname))?;

        self.push_stack(result);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_get_script_globals(&mut self, script: Script<'gc>) -> Result<(), Error<'gc>> {
        let globals = script.globals(self.context)?;

        self.push_stack(globals);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_get_descendants(&mut self, multiname: Gc<'gc, Multiname<'gc>>) -> Result<(), Error<'gc>> {
        let multiname = multiname.fill_with_runtime_params(self)?;
        let object = self.pop_stack().null_check(self, None)?;

        if let Some(descendants) = object
            .as_object()
            .and_then(|o| o.xml_descendants(self, &multiname))
        {
            self.push_stack(descendants);
        } else {
            // Even if it's an object with the "descendants" property, we won't support it.
            let class_name = object
                .instance_class(self)
                .name()
                .to_qualified_name_err_message(self.gc());

            return Err(Error::avm_error(type_error(
                self,
                &format!(
                    "Error #1016: Descendants operator (..) not supported on type {class_name}",
                ),
                1016,
            )?));
        }

        Ok(())
    }

    /// RuffleVita: a property read, write or call on null/undefined. Throws
    /// Flash's TypeError when something up the stack can catch it, else lets
    /// the caller skip the operation (see `rv_lenient`).
    #[cold]
    #[inline(never)]
    fn rv_null_receiver(
        &mut self,
        value: Value<'gc>,
        name: Option<&Multiname<'gc>>,
    ) -> Result<(), Error<'gc>> {
        let call_stack = self.avm2().call_stack();
        if call_stack.borrow().any_catches() || !crate::rv_lenient::allow() {
            return Err(make_null_or_undefined_error(self, value, name));
        }
        let gc = self.gc();
        crate::rv_lenient::note(|| {
            let mut at = crate::string::WString::new();
            if let Some(method) = call_stack.borrow().top() {
                crate::avm2::function::display_function(&mut at, method);
            }
            let field = name.map_or_else(|| "a slot".to_string(), |n| n.to_qualified_name(gc).to_string());
            let what = if matches!(value, Value::Null) { "null" } else { "undefined" };
            format!("{field} of {what} in {at}")
        });
        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_get_slot(&mut self, index: u32) -> Result<(), Error<'gc>> {
        let receiver = self.stack.peek(0);
        if matches!(receiver, Value::Null | Value::Undefined) {
            self.rv_null_receiver(receiver, None)?;
            let _ = self.pop_stack();
            self.push_stack(Value::Undefined);
            return Ok(());
        }
        let stack_top = self.stack.stack_top();

        let object = receiver.as_object().expect("Cannot get_slot on primitive");
        let value = object.get_slot(index);

        // We use `stack_top` instead of `pop_stack` and `push_stack` here
        // because it allows us to skip the extra bounds checks and stack pointer
        // changes. This is important here because getslot is one of the hottest
        // ops in most SWFs.
        stack_top.set(value);

        Ok(())
    }

    /// RuffleVita: GetLocal + GetSlot.
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_get_local_slot(&mut self, register_index: u32, index: u32) -> Result<(), Error<'gc>> {
        let receiver = self.local_register(register_index);
        if matches!(receiver, Value::Null | Value::Undefined) {
            self.rv_null_receiver(receiver, None)?;
            self.push_stack(Value::Undefined);
            return Ok(());
        }
        let object = receiver.as_object().expect("Cannot get_slot on primitive");

        self.push_stack(object.get_slot(index));

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_set_slot(&mut self, index: u32) -> Result<(), Error<'gc>> {
        let value = self.pop_stack();
        let object_value = self.pop_stack();
        if matches!(object_value, Value::Null | Value::Undefined) {
            self.rv_null_receiver(object_value, None)?;
            return Ok(());
        }
        let object = object_value.as_object().expect("Cannot set_slot on primitive");

        object.set_slot(index, value, self)?;

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_set_slot_no_coerce(&mut self, index: u32) -> Result<(), Error<'gc>> {
        let value = self.pop_stack();
        let object_value = self.pop_stack();
        if matches!(object_value, Value::Null | Value::Undefined) {
            self.rv_null_receiver(object_value, None)?;
            return Ok(());
        }
        let object = object_value.as_object().expect("Cannot set_slot on primitive");

        object.set_slot_no_coerce(index, value, self.gc());

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_set_global_slot(&mut self, index: u32) -> Result<(), Error<'gc>> {
        let value = self.pop_stack();

        self.global_scope()
            .as_object()
            .unwrap()
            .set_slot(index, value, self)?;

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_construct(&mut self, arg_count: u32) -> Result<(), Error<'gc>> {
        let args = self.stack.get_args(arg_count as usize);
        let ctor = self.pop_stack();

        let object = ctor.construct(self, args)?;

        self.push_stack(object);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_construct_prop(
        &mut self,
        multiname: Gc<'gc, Multiname<'gc>>,
        arg_count: u32,
    ) -> Result<(), Error<'gc>> {
        let args = self.stack.get_args(arg_count as usize);
        let multiname = multiname.fill_with_runtime_params(self)?;
        let source = self.pop_stack().null_check(self, Some(&multiname))?;

        let ctor = source.get_property(&multiname, self)?;
        let constructed_object = ctor.construct(self, args)?;

        self.push_stack(constructed_object);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_construct_slot(&mut self, index: u32, arg_count: u32) -> Result<(), Error<'gc>> {
        let args = self.stack.get_args(arg_count as usize);
        let source = self
            .pop_stack()
            .null_check(self, None)?
            .as_object()
            .expect("Cannot get_slot on primitive");

        let ctor = source.get_slot(index);
        let constructed_object = ctor.construct(self, args)?;

        self.push_stack(constructed_object);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_construct_super(&mut self, arg_count: u32) -> Result<(), Error<'gc>> {
        let args = self.stack.get_args(arg_count as usize);
        let receiver = self.pop_stack().null_check(self, None)?;

        self.super_init(receiver, args)?;

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_new_activation(&mut self, activation_class: Class<'gc>) -> Result<(), Error<'gc>> {
        // Create the activation object. Activation objects don't have prototypes,
        // and we can give it the Class's vtable because `Class::for_activation`
        // ensures there are only slots on the vtable.
        let instance = ScriptObject::custom_object(
            self.gc(),
            activation_class,
            None,
            activation_class.vtable(),
        );

        self.push_stack(instance);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_new_object(&mut self, num_args: u32) -> Result<(), Error<'gc>> {
        let object = ScriptObject::new_object(self);

        for _ in 0..num_args {
            let value = self.pop_stack();
            let name = self.pop_stack();

            object.set_dynamic_property(name.coerce_to_string(self)?, value, self.gc());
        }

        self.push_stack(object);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_new_function(&mut self, method: Method<'gc>) -> Result<(), Error<'gc>> {
        let scope = self.create_scopechain();

        let new_fn = FunctionObject::from_method(self, method, scope, None, None);

        self.push_stack(new_fn);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_new_class(&mut self, class: Class<'gc>) -> Result<(), Error<'gc>> {
        let base_value = self.pop_stack();

        // When constructing the early classes `Object` and `Class` during globals
        // initialization, we reuse the ClassObject already constructed in
        // `globals::init_early_classes` so that we don't create duplicate
        // ClassObjects for them. We do still run their class initializers now.
        if class == self.avm2().class_defs().object {
            let object_class = self.avm2().classes().object;
            object_class.run_class_initializer(self)?;

            self.push_stack(object_class);
            return Ok(());
        } else if class == self.avm2().class_defs().class {
            let class_class = self.avm2().classes().class;
            class_class.run_class_initializer(self)?;

            self.push_stack(class_class);
            return Ok(());
        }

        // Otherwise, go through the regular ClassObject construction logic

        let class_class = self.avm2().class_defs().class;
        let base_class = base_value.coerce_to_type(self, class_class)?;

        let base_class = match base_class {
            Value::Object(Object::ClassObject(c)) => Some(c),
            Value::Null => None,
            _ => unreachable!("Coercion to Class must return Class or null"),
        };

        // Ensure the provided superclass matches the declared superclass
        if base_class.is_none() && class.super_class().is_some() {
            return Err(make_null_or_undefined_error(self, Value::Null, None));
        } else if base_class.map(|c| c.inner_class_definition()) != class.super_class() {
            return Err(Error::avm_error(verify_error(
                self,
                "Error #1108: The OP_newclass opcode was used with the incorrect base class.",
                1108,
            )?));
        }

        // Finally, actually construct the ClassObject
        let new_class = ClassObject::from_class(self, class, base_class)?;

        self.push_stack(new_class);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_apply_type(&mut self, num_types: u32) -> Result<(), Error<'gc>> {
        let args = self.pop_stack_args(num_types);
        let base = self
            .pop_stack()
            .as_object()
            .ok_or_else(|| make_error_1127(self))?;

        let applied = base.apply(self, &args)?;

        self.push_stack(applied);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_new_array(&mut self, num_args: u32) -> Result<(), Error<'gc>> {
        let args = self.pop_stack_args(num_args);
        let array = ArrayStorage::from_args(&args[..]);
        let array_obj = ArrayObject::from_storage(self, array);

        self.push_stack(array_obj);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_coerce_b(&mut self) -> Result<(), Error<'gc>> {
        let value = self.pop_stack().coerce_to_boolean();

        self.push_stack(value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_coerce_d(&mut self) -> Result<(), Error<'gc>> {
        let value = self.pop_stack().coerce_to_number(self)?;

        self.push_stack(value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_coerce_d_swap_pop(&mut self) -> Result<(), Error<'gc>> {
        let value = self.pop_stack().coerce_to_number(self)?;
        let _ = self.pop_stack();

        self.push_stack(value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_coerce_i(&mut self) -> Result<(), Error<'gc>> {
        let value = self.pop_stack().coerce_to_i32(self)?;

        self.push_stack(value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_coerce_i_swap_pop(&mut self) -> Result<(), Error<'gc>> {
        let value = self.pop_stack().coerce_to_i32(self)?;
        let _ = self.pop_stack();

        self.push_stack(value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_coerce_o(&mut self) -> Result<(), Error<'gc>> {
        let value = self.pop_stack();

        let coerced = match value {
            Value::Undefined | Value::Null => Value::Null,
            _ => value,
        };

        self.push_stack(coerced);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_coerce_s(&mut self) -> Result<(), Error<'gc>> {
        let value = self.pop_stack();

        let coerced = match value {
            Value::Undefined | Value::Null => Value::Null,
            Value::String(_) => value,
            _ => value.coerce_to_string(self)?.into(),
        };

        self.push_stack(coerced);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_coerce_u(&mut self) -> Result<(), Error<'gc>> {
        let value = self.pop_stack().coerce_to_u32(self)?;

        self.push_stack(value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_coerce_u_swap_pop(&mut self) -> Result<(), Error<'gc>> {
        let value = self.pop_stack().coerce_to_u32(self)?;
        let _ = self.pop_stack();

        self.push_stack(value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_convert_o(&mut self) -> Result<(), Error<'gc>> {
        let value = self.pop_stack().null_check(self, None)?;

        self.push_stack(value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_convert_s(&mut self) -> Result<(), Error<'gc>> {
        let value = self.pop_stack().coerce_to_string(self)?;

        self.push_stack(value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_check_filter(&mut self) -> Result<(), Error<'gc>> {
        let xml = self.avm2().class_defs().xml;
        let xml_list = self.avm2().class_defs().xml_list;
        let value = self.pop_stack().null_check(self, None)?;

        if value.is_of_type(xml) || value.is_of_type(xml_list) {
            self.push_stack(value);
        } else {
            let class_name = value.instance_of_class_name(self);

            return Err(Error::avm_error(type_error(
                self,
                &format!("Error #1123: Filter operator not supported on type {class_name}."),
                1123,
            )?));
        }
        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_add(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack();
        let value1 = self.pop_stack();

        let sum_value = match (value1, value2) {
            // note: with not-yet-guaranteed assumption that Integer < 1<<28, this won't overflow.
            (Value::Integer(n1), Value::Integer(n2)) => (n1 + n2).into(),
            (Value::Number(n1), Value::Number(n2)) => (n1 + n2).into(),
            (Value::String(s), value2) => Value::String(AvmString::concat(
                self.gc(),
                s,
                value2.coerce_to_string(self)?,
            )),
            (value1, Value::String(s)) => Value::String(AvmString::concat(
                self.gc(),
                value1.coerce_to_string(self)?,
                s,
            )),
            (Value::Object(value1), Value::Object(value2))
                if (value1.as_xml_list_object().is_some() || value1.as_xml_object().is_some())
                    && (value2.as_xml_list_object().is_some()
                        || value2.as_xml_object().is_some()) =>
            {
                let list = XmlListObject::new(self, None, None);
                // NOTE: Use append here since that correctly sets target property/object.
                list.append(value1.into(), self.gc());
                list.append(value2.into(), self.gc());
                list.into()
            }
            (value1, value2) => {
                let prim_value1 = value1.coerce_to_primitive(None, self)?;
                let prim_value2 = value2.coerce_to_primitive(None, self)?;

                match (prim_value1, prim_value2) {
                    (Value::String(s), value2) => Value::String(AvmString::concat(
                        self.gc(),
                        s,
                        value2.coerce_to_string(self)?,
                    )),
                    (value1, Value::String(s)) => Value::String(AvmString::concat(
                        self.gc(),
                        value1.coerce_to_string(self)?,
                        s,
                    )),
                    (value1, value2) => Value::Number(
                        value1.coerce_to_number(self)? + value2.coerce_to_number(self)?,
                    ),
                }
            }
        };

        self.push_stack(sum_value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_add_i(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack().coerce_to_i32(self)?;
        let value1 = self.pop_stack().coerce_to_i32(self)?;

        self.push_stack(value1.wrapping_add(value2));

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_bitand(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack().coerce_to_i32(self)?;
        let value1 = self.pop_stack().coerce_to_i32(self)?;

        self.push_stack(value1 & value2);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_bitnot(&mut self) -> Result<(), Error<'gc>> {
        let value1 = self.pop_stack().coerce_to_i32(self)?;

        self.push_stack(!value1);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_bitor(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack().coerce_to_i32(self)?;
        let value1 = self.pop_stack().coerce_to_i32(self)?;

        self.push_stack(value1 | value2);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_bitxor(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack().coerce_to_i32(self)?;
        let value1 = self.pop_stack().coerce_to_i32(self)?;

        self.push_stack(value1 ^ value2);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_declocal(&mut self, index: u32) -> Result<(), Error<'gc>> {
        let value = self.local_register(index).coerce_to_number(self)?;

        self.set_local_register(index, value - 1.0);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_declocal_i(&mut self, index: u32) -> Result<(), Error<'gc>> {
        let value = self.local_register(index).coerce_to_i32(self)?;

        self.set_local_register(index, value.wrapping_sub(1));

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_decrement(&mut self) -> Result<(), Error<'gc>> {
        let value = self.pop_stack().coerce_to_number(self)?;

        self.push_stack(value - 1.0);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_decrement_i(&mut self) -> Result<(), Error<'gc>> {
        let value = self.pop_stack().coerce_to_i32(self)?;

        self.push_stack(value.wrapping_sub(1));

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_divide(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack().coerce_to_number(self)?;
        let value1 = self.pop_stack().coerce_to_number(self)?;

        self.push_stack(value1 / value2);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_inclocal(&mut self, index: u32) -> Result<(), Error<'gc>> {
        let value = self.local_register(index).coerce_to_number(self)?;

        self.set_local_register(index, value + 1.0);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_inclocal_i(&mut self, index: u32) -> Result<(), Error<'gc>> {
        let value = self.local_register(index).coerce_to_i32(self)?;

        self.set_local_register(index, value.wrapping_add(1));

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_increment(&mut self) -> Result<(), Error<'gc>> {
        let value = self.pop_stack().coerce_to_number(self)?;

        self.push_stack(value + 1.0);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_increment_i(&mut self) -> Result<(), Error<'gc>> {
        let value = self.pop_stack().coerce_to_i32(self)?;

        self.push_stack(value.wrapping_add(1));

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_lshift(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack().coerce_to_u32(self)?;
        let value1 = self.pop_stack().coerce_to_i32(self)?;

        self.push_stack(value1 << (value2 & 0x1F));

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_modulo(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack().coerce_to_number(self)?;
        let value1 = self.pop_stack().coerce_to_number(self)?;

        self.push_stack(value1 % value2);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_multiply(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack();
        let value1 = self.pop_stack();

        // note: this exists only to preserve int*int -> int behavior
        // to help int-indexing.
        // Once we get a generic implicit double->int conversion,
        // we can reevaluate whether this path is needed.
        if let (Value::Integer(n1), Value::Integer(n2)) = (value1, value2) {
            if let Some(result) = n1.checked_mul(n2) {
                self.push_stack(result);
                return Ok(());
            }
        }
        // RuffleVita: the common case in physics code.
        if let (Value::Number(n1), Value::Number(n2)) = (value1, value2) {
            self.push_stack(n1 * n2);
            return Ok(());
        }
        let value2 = value2.coerce_to_number(self)?;
        let value1 = value1.coerce_to_number(self)?;
        self.push_stack(value1 * value2);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_multiply_i(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack().coerce_to_i32(self)?;
        let value1 = self.pop_stack().coerce_to_i32(self)?;

        self.push_stack(value1.wrapping_mul(value2));

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_negate(&mut self) -> Result<(), Error<'gc>> {
        let value1 = self.pop_stack().coerce_to_number(self)?;

        self.push_stack(-value1);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_negate_i(&mut self) -> Result<(), Error<'gc>> {
        let value1 = self.pop_stack().coerce_to_i32(self)?;

        self.push_stack(value1.wrapping_neg());

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_rshift(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack().coerce_to_u32(self)?;
        let value1 = self.pop_stack().coerce_to_i32(self)?;

        self.push_stack(value1 >> (value2 & 0x1F));

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_subtract(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack();
        let value1 = self.pop_stack();

        let sub_value: Value<'gc> = match (value1, value2) {
            // note: with not-yet-guaranteed assumption that Integer < 1<<28, this won't underflow.
            (Value::Integer(n1), Value::Integer(n2)) => (n1 - n2).into(),
            (Value::Number(n1), Value::Number(n2)) => (n1 - n2).into(),
            _ => {
                let value2 = value2.coerce_to_number(self)?;
                let value1 = value1.coerce_to_number(self)?;
                (value1 - value2).into()
            }
        };

        self.push_stack(sub_value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_subtract_i(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack().coerce_to_i32(self)?;
        let value1 = self.pop_stack().coerce_to_i32(self)?;

        self.push_stack(value1.wrapping_sub(value2));

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_swap(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack();
        let value1 = self.pop_stack();

        self.push_stack(value2);
        self.push_stack(value1);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_urshift(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack().coerce_to_u32(self)?;
        let value1 = self.pop_stack().coerce_to_u32(self)?;

        self.push_stack(value1 >> (value2 & 0x1F));

        Ok(())
    }

    fn check_if_true(&mut self) -> bool {
        let value = self.pop_stack();

        value.coerce_to_boolean()
    }

    /// RuffleVita: pops `a, b` and compares `a < b` (or `b < a` when
    /// `swapped`), for the fused compare-and-branch ops.
    #[inline(always)]
    fn fused_lt(&mut self, swapped: bool) -> Result<Option<bool>, Error<'gc>> {
        let (value1, value2) = self.stack.pop2();
        let (a, b) = if swapped { (value2, value1) } else { (value1, value2) };
        match (a, b) {
            (Value::Integer(a), Value::Integer(b)) => Ok(Some(a < b)),
            (Value::Number(a), Value::Number(b)) => {
                Ok(if a.is_nan() || b.is_nan() { None } else { Some(a < b) })
            }
            _ => a.abstract_lt(&b, self),
        }
    }

    #[inline(always)]
    fn fused_eq(&mut self) -> Result<bool, Error<'gc>> {
        let (value1, value2) = self.stack.pop2();
        match (value1, value2) {
            (Value::Integer(a), Value::Integer(b)) => Ok(a == b),
            (Value::Number(a), Value::Number(b)) => Ok(a == b),
            _ => match value1.quick_eq(&value2) {
                Some(result) => Ok(result),
                None => value1.abstract_eq(&value2, self),
            },
        }
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_strict_equals(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack();
        let value1 = self.pop_stack();
        self.push_stack(value1.strict_eq(&value2));

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_equals(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack();
        let value1 = self.pop_stack();

        let result = value1.abstract_eq(&value2, self)?;

        self.push_stack(result);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_greater_equals(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack();
        let value1 = self.pop_stack();

        let result = !value1.abstract_lt(&value2, self)?.unwrap_or(true);

        self.push_stack(result);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_greater_than(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack();
        let value1 = self.pop_stack();

        let result = value2.abstract_lt(&value1, self)?.unwrap_or(false);

        self.push_stack(result);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_less_equals(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack();
        let value1 = self.pop_stack();

        let result = !value2.abstract_lt(&value1, self)?.unwrap_or(true);

        self.push_stack(result);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_less_than(&mut self) -> Result<(), Error<'gc>> {
        let value2 = self.pop_stack();
        let value1 = self.pop_stack();

        let result = value1.abstract_lt(&value2, self)?.unwrap_or(false);

        self.push_stack(result);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_not(&mut self) -> Result<(), Error<'gc>> {
        let value = self.pop_stack().coerce_to_boolean();

        self.push_stack(!value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_has_next(&mut self) -> Result<(), Error<'gc>> {
        let cur_index = self.pop_stack().coerce_to_i32(self)?;
        let value = self.pop_stack();

        if cur_index < 0 {
            self.push_stack(0);

            return Ok(());
        }

        let object = match value {
            Value::Undefined | Value::Null => None,
            Value::Object(obj) => Some(obj),
            _ => value.proto(self),
        };

        if let Some(object) = object {
            let next_index = object.get_next_enumerant(cur_index as u32, self)?;

            self.push_stack(next_index);
        } else {
            self.push_stack(0);
        }

        Ok(())
    }
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_has_next_2(
        &mut self,
        object_register: u32,
        index_register: u32,
    ) -> Result<(), Error<'gc>> {
        let cur_index = self.local_register(index_register).coerce_to_i32(self)?;

        if cur_index < 0 {
            self.push_stack(false);

            return Ok(());
        }

        let mut cur_index = cur_index as u32;

        let object_reg = self.local_register(object_register);
        let mut result_value = object_reg;
        let mut object = None;

        match object_reg {
            Value::Undefined | Value::Null => {
                cur_index = 0;
            }
            Value::Object(obj) => {
                object = obj.proto();
                cur_index = obj.get_next_enumerant(cur_index, self)?;
            }
            value => {
                let proto = value.proto(self);
                if let Some(proto) = proto {
                    object = proto.proto();
                    cur_index = proto.get_next_enumerant(cur_index, self)?;
                }
            }
        };

        while let (Some(cur_object), 0) = (object, cur_index) {
            cur_index = cur_object.get_next_enumerant(cur_index, self)?;
            result_value = cur_object.into();

            object = cur_object.proto();
        }

        if cur_index == 0 {
            result_value = Value::Null;
        }

        self.push_stack(cur_index != 0);
        self.set_local_register(index_register, cur_index);
        self.set_local_register(object_register, result_value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_next_name(&mut self) -> Result<(), Error<'gc>> {
        let cur_index = self.pop_stack().coerce_to_i32(self)?;
        let value = self.pop_stack();

        if cur_index <= 0 {
            self.push_stack(Value::Null);

            return Ok(());
        }

        let object = match value.null_check(self, None)? {
            Value::Object(obj) => obj,
            value => value
                .proto(self)
                .expect("Primitives always have a prototype"),
        };

        let name = object.get_enumerant_name(cur_index as u32, self)?;
        self.push_stack(name);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_next_value(&mut self) -> Result<(), Error<'gc>> {
        let cur_index = self.pop_stack().coerce_to_i32(self)?;
        let value = self.pop_stack();

        if cur_index <= 0 {
            self.push_stack(Value::Undefined);

            return Ok(());
        }

        let object = match value.null_check(self, None)? {
            Value::Object(obj) => obj,
            value => value
                .proto(self)
                .expect("Primitives always have a prototype"),
        };

        let value = object.get_enumerant_value(cur_index as u32, self)?;
        self.push_stack(value);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_is_type(&mut self, class: Class<'gc>) -> Result<(), Error<'gc>> {
        let value = self.pop_stack();

        let is_instance_of = value.is_of_type(class);
        self.push_stack(is_instance_of);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_is_type_late(&mut self) -> Result<(), Error<'gc>> {
        let Some(type_object) = self
            .pop_stack()
            .as_object()
            .and_then(|o| o.as_class_object())
        else {
            return Err(Error::avm_error(type_error(
                self,
                "Error #1041: The right-hand side of operator must be a class.",
                1041,
            )?));
        };
        let value = self.pop_stack();

        let is_instance_of = value.is_of_type(type_object.inner_class_definition());
        self.push_stack(is_instance_of);

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_as_type(&mut self, class: Class<'gc>) -> Result<(), Error<'gc>> {
        let value = self.pop_stack();

        if value.is_of_type(class) {
            self.push_stack(value);
        } else {
            self.push_stack(Value::Null);
        }

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_as_type_late(&mut self) -> Result<(), Error<'gc>> {
        let class = self.pop_stack();

        if matches!(class, Value::Undefined) {
            return Err(make_null_or_undefined_error(self, class, None));
        }

        if let Some(class) = class.as_object() {
            let Some(class) = class.as_class_object() else {
                return Err(Error::avm_error(type_error(
                    self,
                    "Error #1041: The right-hand side of operator must be a class.",
                    1041,
                )?));
            };
            let value = self.pop_stack();

            if value.is_of_type(class.inner_class_definition()) {
                self.push_stack(value);
            } else {
                self.push_stack(Value::Null);
            }

            Ok(())
        } else {
            // Primitive values and null both throw this error
            Err(make_null_or_undefined_error(self, Value::Null, None))
        }
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_instance_of(&mut self) -> Result<(), Error<'gc>> {
        let Some(type_object) = self.pop_stack().as_object() else {
            return Err(Error::avm_error(type_error(
                self,
                "Error #1040: The right-hand side of instanceof must be a class or function.",
                1040,
            )?));
        };

        if type_object.as_class_object().is_none() && type_object.as_function_object().is_none() {
            return Err(Error::avm_error(type_error(
                self,
                "Error #1040: The right-hand side of instanceof must be a class or function.",
                1040,
            )?));
        };

        let value = self.pop_stack();

        match value {
            Value::Undefined => return Err(make_null_or_undefined_error(self, value, None)),
            Value::Null => self.push_stack(false),
            value => {
                let is_instance_of = value.is_instance_of(self, type_object);

                self.push_stack(is_instance_of);
            }
        }

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_type_of(&mut self) -> Result<(), Error<'gc>> {
        let value = self.pop_stack();

        let type_name = match value {
            Value::Undefined => istr!(self, "undefined"),
            Value::Null => istr!(self, "object"),
            Value::Bool(_) => istr!(self, "boolean"),
            Value::Number(_) | Value::Integer(_) => istr!(self, "number"),
            Value::Object(o) => {
                let classes = self.avm2().class_defs();

                match o {
                    Object::FunctionObject(_) => {
                        if o.instance_class() == classes.function {
                            istr!(self, "function")
                        } else {
                            // Subclasses always have a typeof = "object"
                            istr!(self, "object")
                        }
                    }
                    Object::XmlObject(_) | Object::XmlListObject(_) => {
                        if o.instance_class() == classes.xml_list
                            || o.instance_class() == classes.xml
                        {
                            istr!(self, "xml")
                        } else {
                            // Subclasses always have a typeof = "object"
                            istr!(self, "object")
                        }
                    }
                    _ => istr!(self, "object"),
                }
            }
            Value::String(_) => istr!(self, "string"),
        };

        self.push_stack(Value::String(type_name));

        Ok(())
    }

    /// Implements `Op::Dxns`
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_dxns(&mut self) -> Result<(), Error<'gc>> {
        Err("Unimplemented opcode Dxns.".into())
    }

    /// Implements `Op::DxnsLate`
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_dxns_late(&mut self) -> Result<(), Error<'gc>> {
        let _ = self.pop_stack();
        Err("Unimplemented opcode DxnsLate.".into())
    }

    /// Implements `Op::EscXAttr`
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_esc_xattr(&mut self) -> Result<(), Error<'gc>> {
        let s = self.pop_stack().coerce_to_string(self)?;

        // Implementation of `EscapeAttributeValue` from ECMA-357(10.2.1.2)
        let r = escape_attribute_value(s);
        self.push_stack(AvmString::new(self.gc(), r));

        Ok(())
    }

    /// Implements `Op::EscXElem`
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_esc_elem(&mut self) -> Result<(), Error<'gc>> {
        let r = match self.pop_stack() {
            // We explicitly call toXMLString on Xml/XmlListObject since the toString of these objects have special handling for simple content, which is not used here.
            Value::Object(Object::XmlObject(x)) => x.as_xml_string(self),
            Value::Object(Object::XmlListObject(x)) => x.as_xml_string(self),
            // contrary to the avmplus documentation, this escapes the value on the top of the stack using EscapeElementValue from ECMA-357 *NOT* EscapeAttributeValue.
            x => AvmString::new(self.gc(), escape_element_value(x.coerce_to_string(self)?)),
        };

        self.push_stack(r);

        Ok(())
    }

    /// Implements `Op::LookupSwitch`
    fn lookup_switch(&mut self, lookup_switch: &LookupSwitch) -> usize {
        let index = self.pop_stack().as_i32();

        let default_offset = lookup_switch.default_offset.clone();
        let case_offsets = &lookup_switch.case_offsets;

        case_offsets
            .get(index as usize)
            .cloned()
            .unwrap_or(default_offset)
            .get()
    }

    /// Implements `Op::Coerce`
    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_coerce(&mut self, class: Class<'gc>) -> Result<(), Error<'gc>> {
        let val = self.pop_stack();
        let x = val.coerce_to_type(self, class)?;

        self.push_stack(x);
        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_coerce_swap_pop(&mut self, class: Class<'gc>) -> Result<(), Error<'gc>> {
        let val = self.pop_stack();
        let _ = self.pop_stack();

        let x = val.coerce_to_type(self, class)?;

        self.push_stack(x);
        Ok(())
    }

    pub fn domain(&self) -> Domain<'gc> {
        self.outer.domain()
    }

    fn domain_memory(&self) -> ByteArrayObject<'gc> {
        self.outer.domain().domain_memory()
    }

    /// Implements `Op::Si8`
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_si8(&mut self) -> Result<(), Error<'gc>> {
        let address = self.pop_stack().coerce_to_i32(self)?;
        let val = self.pop_stack().coerce_to_i32(self)? as i8;
        let mut dm = self.domain_memory().storage_mut();

        let Ok(address) = usize::try_from(address) else {
            return Err(make_error_1506(self));
        };

        if address >= dm.len() {
            return Err(make_error_1506(self));
        }

        dm.set_nongrowing(address, val as u8);

        Ok(())
    }

    /// Implements `Op::Si16`
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_si16(&mut self) -> Result<(), Error<'gc>> {
        let address = self.pop_stack().coerce_to_i32(self)?;
        let val = self.pop_stack().coerce_to_i32(self)? as i16;
        let mut dm = self.domain_memory().storage_mut();

        let Ok(address) = usize::try_from(address) else {
            return Err(make_error_1506(self));
        };
        if address > dm.len() - 2 {
            return Err(make_error_1506(self));
        }
        dm.write_at_nongrowing(&val.to_le_bytes(), address)
            .map_err(|e| e.to_avm(self))?;

        Ok(())
    }

    /// Implements `Op::Si32`
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_si32(&mut self) -> Result<(), Error<'gc>> {
        let address = self.pop_stack().coerce_to_i32(self)?;
        let val = self.pop_stack().coerce_to_i32(self)?;
        let mut dm = self.domain_memory().storage_mut();

        let Ok(address) = usize::try_from(address) else {
            return Err(make_error_1506(self));
        };
        if address > dm.len() - 4 {
            return Err(make_error_1506(self));
        }
        dm.write_at_nongrowing(&val.to_le_bytes(), address)
            .map_err(|e| e.to_avm(self))?;

        Ok(())
    }

    /// Implements `Op::Sf32`
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_sf32(&mut self) -> Result<(), Error<'gc>> {
        let address = self.pop_stack().coerce_to_i32(self)?;
        let val = self.pop_stack().coerce_to_number(self)? as f32;
        let mut dm = self.domain_memory().storage_mut();

        let Ok(address) = usize::try_from(address) else {
            return Err(make_error_1506(self));
        };
        if address > dm.len() - 4 {
            return Err(make_error_1506(self));
        }
        dm.write_at_nongrowing(&val.to_le_bytes(), address)
            .map_err(|e| e.to_avm(self))?;

        Ok(())
    }

    /// Implements `Op::Sf64`
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_sf64(&mut self) -> Result<(), Error<'gc>> {
        let address = self.pop_stack().coerce_to_i32(self)?;
        let val = self.pop_stack().coerce_to_number(self)?;
        let mut dm = self.domain_memory().storage_mut();

        let Ok(address) = usize::try_from(address) else {
            return Err(make_error_1506(self));
        };
        if address > dm.len() - 8 {
            return Err(make_error_1506(self));
        }
        dm.write_at_nongrowing(&val.to_le_bytes(), address)
            .map_err(|e| e.to_avm(self))?;

        Ok(())
    }

    /// Implements `Op::Li8`
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_li8(&mut self) -> Result<(), Error<'gc>> {
        let address = self.pop_stack().coerce_to_u32(self)? as usize;
        let dm = self.domain_memory().storage();

        let val = dm.get(address);

        if let Some(val) = val {
            self.push_stack(val);
        } else {
            return Err(make_error_1506(self));
        }

        Ok(())
    }

    /// Implements `Op::Li16`
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_li16(&mut self) -> Result<(), Error<'gc>> {
        let address = self.pop_stack().coerce_to_u32(self)? as usize;
        let dm = self.domain_memory().storage();

        if address > dm.len() - 2 {
            return Err(make_error_1506(self));
        }

        let val = dm.read_at(2, address).map_err(|e| e.to_avm(self))?;
        self.push_stack(u16::from_le_bytes(val.try_into().unwrap()));

        Ok(())
    }

    /// Implements `Op::Li32`
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_li32(&mut self) -> Result<(), Error<'gc>> {
        let address = self.pop_stack().coerce_to_u32(self)? as usize;
        let dm = self.domain_memory().storage();

        if address > dm.len() - 4 {
            return Err(make_error_1506(self));
        }

        let val = dm.read_at(4, address).map_err(|e| e.to_avm(self))?;
        self.push_stack(i32::from_le_bytes(val.try_into().unwrap()));
        Ok(())
    }

    /// Implements `Op::Lf32`
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_lf32(&mut self) -> Result<(), Error<'gc>> {
        let address = self.pop_stack().coerce_to_u32(self)? as usize;
        let dm = self.domain_memory().storage();

        if address > dm.len() - 4 {
            return Err(make_error_1506(self));
        }

        let val = dm.read_at(4, address).map_err(|e| e.to_avm(self))?;
        self.push_stack(f32::from_le_bytes(val.try_into().unwrap()));

        Ok(())
    }

    /// Implements `Op::Lf64`
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_lf64(&mut self) -> Result<(), Error<'gc>> {
        let address = self.pop_stack().coerce_to_u32(self)? as usize;
        let dm = self.domain_memory().storage();

        if address > dm.len() - 8 {
            return Err(make_error_1506(self));
        }

        let val = dm.read_at(8, address).map_err(|e| e.to_avm(self))?;
        self.push_stack(f64::from_le_bytes(val.try_into().unwrap()));
        Ok(())
    }

    /// Implements `Op::Sxi1`
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_sxi1(&mut self) -> Result<(), Error<'gc>> {
        let val = self.pop_stack().coerce_to_i32(self)?;

        let val = val.wrapping_shl(31).wrapping_shr(31);

        self.push_stack(Value::Integer(val));

        Ok(())
    }

    /// Implements `Op::Sxi8`
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_sxi8(&mut self) -> Result<(), Error<'gc>> {
        let val = self.pop_stack().coerce_to_i32(self)?;

        let val = (val.wrapping_shl(23).wrapping_shr(23) & 0xFF) as i8 as i32;

        self.push_stack(Value::Integer(val));

        Ok(())
    }

    /// Implements `Op::Sxi16`
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_sxi16(&mut self) -> Result<(), Error<'gc>> {
        let val = self.pop_stack().coerce_to_i32(self)?;

        let val = (val.wrapping_shl(15).wrapping_shr(15) & 0xFFFF) as i16 as i32;

        self.push_stack(Value::Integer(val));

        Ok(())
    }

    #[cfg(feature = "avm_debug")]
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_debug(
        &mut self,
        is_local_register: bool,
        register_name: AvmAtom<'gc>,
        register: u8,
    ) -> Result<(), Error<'gc>> {
        if is_local_register {
            if (register as usize) < self.num_locals {
                let value = self.local_register(register as u32);

                avm_debug!(self.avm2(), "Debug: {register_name} = {value:?}");
            } else {
                avm_debug!(
                    self.avm2(),
                    "Debug: {register_name} = <out-of-bounds register #{register}>",
                );
            }
        } else {
            avm_debug!(self.avm2(), "Unknown debugging mode!");
        }

        Ok(())
    }

    #[cfg(not(feature = "avm_debug"))]
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_debug(
        &mut self,
        _is_local_register: bool,
        _register_name: AvmAtom<'gc>,
        _register: u8,
    ) -> Result<(), Error<'gc>> {
        Ok(())
    }

    #[cfg(feature = "avm_debug")]
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_debug_file(&mut self, file_name: AvmAtom<'gc>) -> Result<(), Error<'gc>> {
        avm_debug!(self.avm2(), "File: {file_name}");

        Ok(())
    }

    #[cfg(not(feature = "avm_debug"))]
    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_debug_file(&mut self, _file_name: AvmAtom<'gc>) -> Result<(), Error<'gc>> {
        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_debug_line(&mut self, line_num: u32) -> Result<(), Error<'gc>> {
        avm_debug!(self.avm2(), "Line: {line_num}");

        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_bkpt(&mut self) -> Result<(), Error<'gc>> {
        // while a debugger is not attached, this is a no-op
        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_bkpt_line(&mut self, _line_num: u32) -> Result<(), Error<'gc>> {
        // while a debugger is not attached, this is a no-op
        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    fn op_timestamp(&mut self) -> Result<(), Error<'gc>> {
        // while a debugger is not attached, this is a no-op
        Ok(())
    }

    #[cfg_attr(feature = "rv_outline", inline(never))]
    // RuffleVita: also called from aot_execute; keep it inlined into run_actions.
    #[cfg_attr(not(feature = "rv_outline"), inline(always))]
    fn op_throw(&mut self) -> Result<(), Error<'gc>> {
        let error_val = self.pop_stack();
        Err(Error::avm_error(error_val))
    }
}

/// RuffleVita: the movie of an activation's caller. Bytecode methods keep
/// their translation unit (a free copy) and only make an `Arc<SwfMovie>` when
/// something asks for it: cloning and dropping the `Arc` on every AS3 call
/// is two atomic operations, which the Vita's ARM cores pay dearly for.
#[derive(Clone)]
pub enum CallerMovie<'gc> {
    None,
    Unit(TranslationUnit<'gc>),
    #[allow(dead_code)]
    Movie(Arc<SwfMovie>),
}

/// RuffleVita: what AOT-compiled methods (`crate::avm2::aot`) use of the
/// interpreter. Compiled code keeps locals and the operand stack in Rust
/// variables, and hands the ops it doesn't compile itself to the
/// interpreter's own handlers: it pushes the op's operands onto this
/// activation's operand stack, calls `aot_execute`, and pops the result.
#[allow(dead_code)] // Used by generated code, which may be empty.
impl<'gc> Activation<'_, 'gc> {
    /// Runs one op that only works on the operand stack (and the scope
    /// stack, globals and objects), exactly as `run_actions` would. Returns
    /// false for ops that touch locals or control flow, which compiled code
    /// must handle itself (the translator never delegates those).
    pub(crate) fn aot_execute(&mut self, op: &Op<'gc>) -> Result<bool, Error<'gc>> {
        match op {
            Op::PushNamespace { namespace } => self.op_push_namespace(*namespace),
            Op::PushString { string } => self.op_push_string(*string),
            Op::Call { num_args } => self.op_call(*num_args),
            Op::CallMethod { index, num_args, push_return_value } => {
                self.op_call_method(*index, *num_args, *push_return_value)
            }
            Op::CallNative { method, num_args, push_return_value } => {
                self.op_call_native(*method, *num_args, *push_return_value)
            }
            Op::CallProperty { multiname, num_args } => self.op_call_property(*multiname, *num_args),
            Op::CallPropLex { multiname, num_args } => self.op_call_prop_lex(*multiname, *num_args),
            Op::CallPropVoid { multiname, num_args } => self.op_call_prop_void(*multiname, *num_args),
            Op::CallStatic { method, num_args } => self.op_call_static(*method, *num_args),
            Op::CallSuper { multiname, num_args } => self.op_call_super(*multiname, *num_args),
            Op::GetPropertyStatic { multiname } => self.op_get_property_static(*multiname),
            Op::GetPropertyFast { multiname } => self.op_get_property_fast(*multiname),
            Op::GetPropertySlow { multiname } => self.op_get_property_slow(*multiname),
            Op::SetPropertyStatic { multiname } => self.op_set_property_static(*multiname),
            Op::SetPropertyFast { multiname } => self.op_set_property_fast(*multiname),
            Op::SetPropertySlow { multiname } => self.op_set_property_slow(*multiname),
            Op::InitProperty { multiname } => self.op_init_property(*multiname),
            Op::DeleteProperty { multiname } => self.op_delete_property(*multiname),
            Op::GetSuper { multiname } => self.op_get_super(*multiname),
            Op::SetSuper { multiname } => self.op_set_super(*multiname),
            Op::In => self.op_in(),
            Op::PushScope => self.op_push_scope(),
            Op::PushWith => self.op_push_with(),
            Op::PopScope => self.op_pop_scope(),
            Op::FindProperty { multiname } => self.op_find_property(*multiname),
            Op::FindPropStrict { multiname } => self.op_find_prop_strict(*multiname),
            Op::GetDescendants { multiname } => self.op_get_descendants(*multiname),
            Op::SetGlobalSlot { index } => self.op_set_global_slot(*index),
            Op::Construct { num_args } => self.op_construct(*num_args),
            Op::ConstructProp { multiname, num_args } => self.op_construct_prop(*multiname, *num_args),
            Op::ConstructSlot { index, num_args } => self.op_construct_slot(*index, *num_args),
            Op::ConstructSuper { num_args } => self.op_construct_super(*num_args),
            Op::NewObject { num_args } => self.op_new_object(*num_args),
            Op::NewFunction { method } => self.op_new_function(*method),
            Op::ApplyType { num_types } => self.op_apply_type(*num_types),
            Op::NewArray { num_args } => self.op_new_array(*num_args),
            Op::CoerceO => self.op_coerce_o(),
            Op::CoerceS => self.op_coerce_s(),
            Op::ConvertO => self.op_convert_o(),
            Op::ConvertS => self.op_convert_s(),
            Op::Add => self.op_add(),
            Op::AddI => self.op_add_i(),
            Op::Modulo => self.op_modulo(),
            Op::Multiply => self.op_multiply(),
            Op::Subtract => self.op_subtract(),
            Op::Equals => self.op_equals(),
            Op::StrictEquals => self.op_strict_equals(),
            Op::LessThan => self.op_less_than(),
            Op::LessEquals => self.op_less_equals(),
            Op::GreaterThan => self.op_greater_than(),
            Op::GreaterEquals => self.op_greater_equals(),
            Op::IsType { class } => self.op_is_type(*class),
            Op::IsTypeLate => self.op_is_type_late(),
            Op::AsType { class } => self.op_as_type(*class),
            Op::AsTypeLate => self.op_as_type_late(),
            Op::InstanceOf => self.op_instance_of(),
            Op::TypeOf => self.op_type_of(),
            Op::Coerce { class } => self.op_coerce(*class),
            Op::CoerceSwapPop { class } => self.op_coerce_swap_pop(*class),
            Op::GetScopeObject { index } => self.op_get_scope_object(*index),
            Op::Throw => self.op_throw(),
            _ => return Ok(false),
        }?;
        Ok(true)
    }

    /// `ReturnValue`: coerces `value` to the return type the op carries.
    pub(crate) fn aot_return_value(&mut self, value: Value<'gc>, op: &Op<'gc>) -> Result<Value<'gc>, Error<'gc>> {
        match op {
            Op::ReturnValue { return_type: Some(class) } => value.coerce_to_type(self, *class),
            _ => Ok(value),
        }
    }

    /// `ReturnVoid`.
    pub(crate) fn aot_return_void(&mut self, op: &Op<'gc>) -> Value<'gc> {
        match op {
            Op::ReturnVoid { return_type } => self.return_void(*return_type),
            _ => Value::Undefined,
        }
    }

    /// The script timeout check `run_actions` does on backward branches.
    #[inline(always)]
    pub(crate) fn aot_timeout_check(&mut self) -> Result<(), Error<'gc>> {
        self.timeout_check()
    }

    /// `LookupSwitch`: the target op index for `index_value`.
    pub(crate) fn aot_lookup_switch(&mut self, index_value: Value<'gc>, op: &Op<'gc>) -> usize {
        let Op::LookupSwitch(lookup_switch) = op else { unreachable!("not a LookupSwitch") };
        self.push_stack(index_value);
        self.lookup_switch(lookup_switch)
    }

    /// Runs a compiled leaf method (`aot::LeafFn`) on this activation. While
    /// it runs, the activation has the callee's outer scope, caller domain
    /// and caller movie: all a leaf reads of its own activation.
    #[inline(always)]
    pub(crate) fn aot_run_leaf<R>(
        &mut self,
        method: Method<'gc>,
        outer: ScopeChain<'gc>,
        run: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let saved_outer = std::mem::replace(&mut self.outer, outer);
        let saved_domain = std::mem::replace(&mut self.caller_domain, Some(outer.domain()));
        let saved_movie = std::mem::replace(&mut self.caller_movie, CallerMovie::Unit(method.translation_unit()));
        let result = run(self);
        self.outer = saved_outer;
        self.caller_domain = saved_domain;
        self.caller_movie = saved_movie;
        result
    }
}

/// RuffleVita: what JIT-compiled methods (`crate::avm2::jit`) use of the
/// interpreter. Compiled code keeps the interpreter's own frame up to date
/// around every call, so any op can run here and the interpreter can take
/// over at any op.
#[cfg(target_arch = "arm")]
impl<'gc> Activation<'_, 'gc> {
    /// The frame (locals, then operand stack) and its stack pointer.
    pub(crate) fn jit_frame(&mut self) -> (*mut Value<'gc>, *mut usize) {
        self.stack.raw()
    }

    /// Makes sure the frame has room for `size` values; false if it can't.
    #[inline(always)]
    pub(crate) fn jit_grow_frame(&mut self, size: usize) -> bool {
        self.stack.capacity() >= size || self.context.avm2.stack.grow_stack_frame(&mut self.stack, size)
    }

    /// The running method's application domain.
    pub(crate) fn jit_domain(&self) -> crate::avm2::domain::Domain<'gc> {
        self.outer.domain()
    }

    /// Op `ip` of an inlined body has run: interprets the rest of the body,
    /// and leaves this activation as after the call.
    pub(crate) fn jit_finish_inlined(&mut self, i: &crate::avm2::jit::body::Inlined<'gc>, ip: usize) -> Result<(), Error<'gc>> {
        let callee = i.vtable.get_full_method(i.index).expect("it was inlined");
        let method = callee.method;
        let base = self.num_locals + i.base;
        let value = if let Op::ReturnValue { .. } = method.get_verified_info().parsed_code[ip] {
            self.stack.peek(0) // Coerced by the op.
        } else {
            let mut operands = vec![];
            while self.stack.len() > base {
                operands.push(self.pop_stack());
            }
            let body = method.body().expect("it was inlined");
            let num_locals = body.num_locals as usize;
            let stack = self.context.avm2.stack;
            let outer = callee.scope();
            let locals: Vec<_> = i.map.iter().map(|l| self.stack.value_at(*l as usize)).collect();
            let mut act = Activation {
                num_locals,
                outer,
                caller_domain: Some(outer.domain()),
                caller_movie: CallerMovie::Unit(method.translation_unit()),
                bound_superclass_object: callee.super_class_obj,
                stack: stack.get_sized_frame(num_locals, num_locals + body.max_stack as usize),
                scope_depth: self.context.avm2.scope_stack.len(),
                is_interpreter: method.is_interpreted(),
                context: &mut *self.context,
            };
            for (k, value) in locals.iter().enumerate() {
                act.stack.set_value_at(k, *value);
            }
            act.reset_stack();
            let mut result = Ok(());
            if i.push_scope.is_some_and(|push| ip >= push) {
                act.push_stack(locals[0]);
                result = act.op_push_scope();
            }
            for value in operands.into_iter().rev() {
                act.push_stack(value);
            }
            let mc = act.gc();
            act.context.avm2.push_call(mc, method);
            let result = result.and_then(|()| act.run_actions_from(method, ip + 1));
            act.cleanup();
            act.context.avm2.pop_call(mc);
            result?
        };
        self.stack.set_stack_pointer(base);
        if i.push_return_value {
            self.push_stack(value);
        }
        Ok(())
    }

    pub(crate) fn jit_timeout_counter(&mut self) -> *mut u32 {
        &raw mut *self.context.actions_since_timeout_check
    }

    pub(crate) fn jit_handle_err(&mut self, method: Method<'gc>, ip: usize, error: Error<'gc>) -> Result<usize, Error<'gc>> {
        self.handle_err(method, ip + 1, error)
    }

    pub(crate) fn jit_return_value(&mut self, op: &Op<'gc>) -> Result<Value<'gc>, Error<'gc>> {
        let Op::ReturnValue { return_type } = op else { unreachable!("not ReturnValue") };
        self.return_value(*return_type)
    }

    pub(crate) fn jit_return_void(&mut self, return_type: Option<Class<'gc>>) -> Value<'gc> {
        self.return_void(return_type)
    }

    pub(crate) fn jit_lookup_switch(&mut self, op: &Op<'gc>) -> usize {
        let Op::LookupSwitch(lookup_switch) = op else { unreachable!("not LookupSwitch") };
        self.lookup_switch(lookup_switch)
    }

    /// Whether the conditional branch `op` is taken.
    #[inline(never)]
    pub(crate) fn jit_branch(&mut self, op: &Op<'gc>) -> Result<bool, Error<'gc>> {
        Ok(match op {
            Op::IfTrue { .. } => self.check_if_true(),
            Op::IfFalse { .. } => !self.check_if_true(),
            Op::IfLt { .. } => self.fused_lt(false)? == Some(true),
            Op::IfNotLt { .. } => self.fused_lt(false)? != Some(true),
            Op::IfGe { .. } => self.fused_lt(false)? == Some(false),
            Op::IfNotGe { .. } => self.fused_lt(false)? != Some(false),
            Op::IfGt { .. } => self.fused_lt(true)? == Some(true),
            Op::IfNotGt { .. } => self.fused_lt(true)? != Some(true),
            Op::IfLe { .. } => self.fused_lt(true)? == Some(false),
            Op::IfNotLe { .. } => self.fused_lt(true)? != Some(false),
            Op::IfEq { .. } => self.fused_eq()?,
            Op::IfNotEq { .. } => !self.fused_eq()?,
            Op::IfStrictEq { .. } => {
                let (value1, value2) = self.stack.pop2();
                value1.strict_eq(&value2)
            }
            Op::IfNotStrictEq { .. } => {
                let (value1, value2) = self.stack.pop2();
                !value1.strict_eq(&value2)
            }
            _ => unreachable!("JIT: not a conditional branch: {op:?}"),
        })
    }

    /// Runs one op exactly as `run_actions` would. Never called for branches
    /// and returns.
    #[inline(never)]
    pub(crate) fn jit_step(&mut self, method: Method<'gc>, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        match op {
                Op::PushDouble { value } => self.op_push_double(*value),
            Op::PushFalse => self.op_push_false(),
            Op::PushInt { value } => self.op_push_int(*value),
            Op::PushNamespace { namespace } => self.op_push_namespace(*namespace),
            Op::PushNull => self.op_push_null(),
            Op::PushShort { value } => self.op_push_short(*value),
            Op::PushString { string } => self.op_push_string(*string),
            Op::PushTrue => self.op_push_true(),
            Op::PushUint { value } => self.op_push_uint(*value),
            Op::PushUndefined => self.op_push_undefined(),
            Op::Pop => self.op_pop(),
            Op::Dup => self.op_dup(),
            Op::GetLocal { index } => self.op_get_local(*index),
            Op::GetLocalSlot { index, slot } => self.op_get_local_slot(*index, *slot),
            Op::GetLocal2 { first, second } => {
                let (a, b) = (self.local_register(*first), self.local_register(*second));
                self.push_stack(a);
                self.push_stack(b);
                Ok(())
            }
            Op::SetLocalGetLocal { set, get } => {
                let value = self.pop_stack();
                self.set_local_register(*set, value);
                let value = self.local_register(*get);
                self.push_stack(value);
                Ok(())
            }
            Op::SetLocal { index } => self.op_set_local(*index),
            Op::StoreLocal { index } => self.op_store_local(*index),
            Op::Kill { index } => self.op_kill(*index),
            Op::Call { num_args } => self.op_call(*num_args),
            Op::CallMethod {
                index,
                num_args,
                push_return_value,
            } => self.op_call_method(*index, *num_args, *push_return_value),
            Op::CallNative {
                method,
                num_args,
                push_return_value,
            } => self.op_call_native(*method, *num_args, *push_return_value),
            Op::CallProperty {
                multiname,
                num_args,
            } => self.op_call_property(*multiname, *num_args),
            Op::CallPropLex {
                multiname,
                num_args,
            } => self.op_call_prop_lex(*multiname, *num_args),
            Op::CallPropVoid {
                multiname,
                num_args,
            } => self.op_call_prop_void(*multiname, *num_args),
            Op::CallStatic { method, num_args } => self.op_call_static(*method, *num_args),
            Op::CallSuper {
                multiname,
                num_args,
            } => self.op_call_super(*multiname, *num_args),
            Op::GetPropertyStatic { multiname } => self.op_get_property_static(*multiname),
            Op::GetPropertyFast { multiname } => self.op_get_property_fast(*multiname),
            Op::GetPropertySlow { multiname } => self.op_get_property_slow(*multiname),
            Op::SetPropertyStatic { multiname } => self.op_set_property_static(*multiname),
            Op::SetPropertyFast { multiname } => self.op_set_property_fast(*multiname),
            Op::SetPropertySlow { multiname } => self.op_set_property_slow(*multiname),
            Op::InitProperty { multiname } => self.op_init_property(*multiname),
            Op::DeleteProperty { multiname } => self.op_delete_property(*multiname),
            Op::GetSuper { multiname } => self.op_get_super(*multiname),
            Op::SetSuper { multiname } => self.op_set_super(*multiname),
            Op::In => self.op_in(),
            Op::PushScope => self.op_push_scope(),
            Op::NewCatch { index } => self.op_newcatch(method, *index),
            Op::PushWith => self.op_push_with(),
            Op::PopScope => self.op_pop_scope(),
            Op::GetOuterScope { index } => self.op_get_outer_scope(*index),
            Op::GetScopeObject { index } => self.op_get_scope_object(*index),
            Op::FindDef { multiname } => self.op_find_def(*multiname),
            Op::FindProperty { multiname } => self.op_find_property(*multiname),
            Op::FindPropStrict { multiname } => self.op_find_prop_strict(*multiname),
            Op::GetScriptGlobals { script } => self.op_get_script_globals(*script),
            Op::GetDescendants { multiname } => self.op_get_descendants(*multiname),
            Op::GetSlot { index } => self.op_get_slot(*index),
            Op::SetSlot { index } => self.op_set_slot(*index),
            Op::SetSlotNoCoerce { index } => self.op_set_slot_no_coerce(*index),
            Op::SetGlobalSlot { index } => self.op_set_global_slot(*index),
            Op::Construct { num_args } => self.op_construct(*num_args),
            Op::ConstructProp {
                multiname,
                num_args,
            } => self.op_construct_prop(*multiname, *num_args),
            Op::ConstructSlot { index, num_args } => self.op_construct_slot(*index, *num_args),
            Op::ConstructSuper { num_args } => self.op_construct_super(*num_args),
            Op::NewActivation { activation_class } => self.op_new_activation(*activation_class),
            Op::NewObject { num_args } => self.op_new_object(*num_args),
            Op::NewFunction { method } => self.op_new_function(*method),
            Op::NewClass { class } => self.op_new_class(*class),
            Op::ApplyType { num_types } => self.op_apply_type(*num_types),
            Op::NewArray { num_args } => self.op_new_array(*num_args),
            Op::CoerceA => Ok(()),
            Op::CoerceB => self.op_coerce_b(),
            Op::CoerceD => self.op_coerce_d(),
            Op::CoerceDSwapPop => self.op_coerce_d_swap_pop(),
            Op::CoerceI => self.op_coerce_i(),
            Op::CoerceISwapPop => self.op_coerce_i_swap_pop(),
            Op::CoerceO => self.op_coerce_o(),
            Op::CoerceS => self.op_coerce_s(),
            Op::CoerceU => self.op_coerce_u(),
            Op::CoerceUSwapPop => self.op_coerce_u_swap_pop(),
            Op::ConvertO => self.op_convert_o(),
            Op::ConvertS => self.op_convert_s(),
            Op::Add => self.op_add(),
            Op::AddI => self.op_add_i(),
            Op::BitAnd => self.op_bitand(),
            Op::BitNot => self.op_bitnot(),
            Op::BitOr => self.op_bitor(),
            Op::BitXor => self.op_bitxor(),
            Op::DecLocal { index } => self.op_declocal(*index),
            Op::DecLocalI { index } => self.op_declocal_i(*index),
            Op::Decrement => self.op_decrement(),
            Op::DecrementI => self.op_decrement_i(),
            Op::Divide => self.op_divide(),
            Op::IncLocal { index } => self.op_inclocal(*index),
            Op::IncLocalI { index } => self.op_inclocal_i(*index),
            Op::Increment => self.op_increment(),
            Op::IncrementI => self.op_increment_i(),
            Op::LShift => self.op_lshift(),
            Op::Modulo => self.op_modulo(),
            Op::Multiply => self.op_multiply(),
            Op::MultiplyI => self.op_multiply_i(),
            Op::Negate => self.op_negate(),
            Op::NegateI => self.op_negate_i(),
            Op::RShift => self.op_rshift(),
            Op::Subtract => self.op_subtract(),
            Op::SubtractI => self.op_subtract_i(),
            Op::Swap => self.op_swap(),
            Op::URShift => self.op_urshift(),
            Op::StrictEquals => self.op_strict_equals(),
            Op::Equals => self.op_equals(),
            Op::GreaterEquals => self.op_greater_equals(),
            Op::GreaterThan => self.op_greater_than(),
            Op::LessEquals => self.op_less_equals(),
            Op::LessThan => self.op_less_than(),
            Op::Nop => Ok(()),
            Op::Not => self.op_not(),
            Op::HasNext => self.op_has_next(),
            Op::HasNext2 {
                object_register,
                index_register,
            } => self.op_has_next_2(*object_register, *index_register),
            Op::NextName => self.op_next_name(),
            Op::NextValue => self.op_next_value(),
            Op::IsType { class } => self.op_is_type(*class),
            Op::IsTypeLate => self.op_is_type_late(),
            Op::AsType { class } => self.op_as_type(*class),
            Op::AsTypeLate => self.op_as_type_late(),
            Op::InstanceOf => self.op_instance_of(),
            Op::Debug {
                is_local_register,
                register_name,
                register,
            } => self.op_debug(*is_local_register, *register_name, *register),
            Op::DebugFile { file_name } => self.op_debug_file(*file_name),
            Op::DebugLine { line_num } => self.op_debug_line(*line_num),
            Op::Bkpt => self.op_bkpt(),
            Op::BkptLine { line_num } => self.op_bkpt_line(*line_num),
            Op::Timestamp => self.op_timestamp(),
            Op::TypeOf => self.op_type_of(),
            Op::Dxns { .. } => self.op_dxns(),
            Op::DxnsLate => self.op_dxns_late(),
            Op::EscXAttr => self.op_esc_xattr(),
            Op::EscXElem => self.op_esc_elem(),
            Op::Coerce { class } => self.op_coerce(*class),
            Op::CoerceSwapPop { class } => self.op_coerce_swap_pop(*class),
            Op::CheckFilter => self.op_check_filter(),
            Op::Si8 => self.op_si8(),
            Op::Si16 => self.op_si16(),
            Op::Si32 => self.op_si32(),
            Op::Sf32 => self.op_sf32(),
            Op::Sf64 => self.op_sf64(),
            Op::Li8 => self.op_li8(),
            Op::Li16 => self.op_li16(),
            Op::Li32 => self.op_li32(),
            Op::Lf32 => self.op_lf32(),
            Op::Lf64 => self.op_lf64(),
            Op::Sxi1 => self.op_sxi1(),
            Op::Sxi8 => self.op_sxi8(),
            Op::Sxi16 => self.op_sxi16(),
            Op::Throw => self.op_throw(),

            _ => unreachable!("JIT: a control flow op can't be stepped: {op:?}"),
        }
    }
}

#[cfg(target_arch = "arm")]
impl<'gc> Activation<'_, 'gc> {
    #[inline(always)]
    pub(crate) fn jit_call_method(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::CallMethod { index, num_args, push_return_value } = op else { unreachable!("not CallMethod") };
        self.op_call_method(*index, *num_args, *push_return_value)
    }
    #[inline(always)]
    pub(crate) fn jit_call_native(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::CallNative { method, num_args, push_return_value } = op else { unreachable!("not CallNative") };
        self.op_call_native(*method, *num_args, *push_return_value)
    }
    #[inline(always)]
    pub(crate) fn jit_call_property(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::CallProperty { multiname, num_args } = op else { unreachable!("not CallProperty") };
        self.op_call_property(*multiname, *num_args)
    }
    #[inline(always)]
    pub(crate) fn jit_call_prop_void(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::CallPropVoid { multiname, num_args } = op else { unreachable!("not CallPropVoid") };
        self.op_call_prop_void(*multiname, *num_args)
    }
    #[inline(always)]
    pub(crate) fn jit_get_property_static(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::GetPropertyStatic { multiname } = op else { unreachable!("not GetPropertyStatic") };
        self.op_get_property_static(*multiname)
    }
    #[inline(always)]
    pub(crate) fn jit_set_property_static(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::SetPropertyStatic { multiname } = op else { unreachable!("not SetPropertyStatic") };
        self.op_set_property_static(*multiname)
    }
    #[inline(always)]
    pub(crate) fn jit_coerce(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::Coerce { class } = op else { unreachable!("not Coerce") };
        self.op_coerce(*class)
    }
    #[inline(always)]
    pub(crate) fn jit_construct_slot(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::ConstructSlot { index, num_args } = op else { unreachable!("not ConstructSlot") };
        if let Value::Object(source) = self.stack.peek(*num_args as usize) {
            if let Some(result) = self.jit_fast_construct(source.get_slot(*index), *num_args) {
                self.push_stack(result?);
                return Ok(());
            }
        }
        self.op_construct_slot(*index, *num_args)
    }
    #[inline(always)]
    pub(crate) fn jit_construct(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::Construct { num_args } = op else { unreachable!("not Construct") };
        if let Some(result) = self.jit_fast_construct(self.stack.peek(*num_args as usize), *num_args) {
            self.push_stack(result?);
            return Ok(());
        }
        self.op_construct(*num_args)
    }
    #[inline(always)]
    pub(crate) fn jit_set_slot(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::SetSlot { index } = op else { unreachable!("not SetSlot") };
        self.op_set_slot(*index)
    }
    #[inline(always)]
    pub(crate) fn jit_set_slot_no_coerce(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::SetSlotNoCoerce { index } = op else { unreachable!("not SetSlotNoCoerce") };
        self.op_set_slot_no_coerce(*index)
    }
    #[inline(always)]
    pub(crate) fn jit_get_slot(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::GetSlot { index } = op else { unreachable!("not GetSlot") };
        self.op_get_slot(*index)
    }
    #[inline(always)]
    pub(crate) fn jit_get_outer_scope(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::GetOuterScope { index } = op else { unreachable!("not GetOuterScope") };
        self.op_get_outer_scope(*index)
    }
    #[inline(always)]
    pub(crate) fn jit_get_scope_object(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::GetScopeObject { index } = op else { unreachable!("not GetScopeObject") };
        self.op_get_scope_object(*index)
    }
    #[inline(always)]
    pub(crate) fn jit_push_string(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::PushString { string } = op else { unreachable!("not PushString") };
        self.op_push_string(*string)
    }
    #[inline(always)]
    pub(crate) fn jit_new_array(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::NewArray { num_args } = op else { unreachable!("not NewArray") };
        self.op_new_array(*num_args)
    }
    #[inline(always)]
    pub(crate) fn jit_is_type(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::IsType { class } = op else { unreachable!("not IsType") };
        self.op_is_type(*class)
    }
    #[inline(always)]
    pub(crate) fn jit_as_type(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::AsType { class } = op else { unreachable!("not AsType") };
        self.op_as_type(*class)
    }
    #[inline(always)]
    pub(crate) fn jit_push_scope(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::PushScope = op else { unreachable!("not PushScope") };
        self.op_push_scope()
    }
    #[inline(always)]
    pub(crate) fn jit_equals(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::Equals = op else { unreachable!("not Equals") };
        self.op_equals()
    }
    #[inline(always)]
    pub(crate) fn jit_add(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::Add = op else { unreachable!("not Add") };
        self.op_add()
    }
}

#[cfg(target_arch = "arm")]
impl<'gc> Activation<'_, 'gc> {
    /// `CallMethod` where the callee is compiled and takes exactly these
    /// arguments: what `Value::call_method_with_args`, `exec` and
    /// `init_from_method` do for it, minus everything already known. `None`
    /// (with nothing done) for any other call.
    #[inline(always)]
    fn jit_fast_call(&mut self, index: u32, arg_count: u32) -> Option<Result<Value<'gc>, Error<'gc>>> {
        let arg_count = arg_count as usize;
        let receiver = self.stack.peek(arg_count);
        let Value::Object(object) = receiver else { return None };
        if object.get_bound_method(index).is_some() {
            return None;
        }
        let callee = object.vtable().get_full_method(index)?;
        let method = callee.method;
        let Some(compiled) = crate::avm2::jit::compiled(method) else {
            let pushed = if arg_count == 1 { self.jit_push_element(object, method) } else { None };
            if pushed.is_some() || arg_count > 1 {
                return pushed;
            }
            let argument = [self.stack.peek(0)];
            let arguments = FunctionArgs::from_slice(&argument[..arg_count]);
            let result = crate::avm2::function::call_plain(method, receiver, arguments, self)?;
            for _ in 0..=arg_count {
                let _ = self.pop_stack();
            }
            return Some(result);
        };
        if compiled.fast_params? != arg_count {
            return None;
        }
        let budget = compiled.leaf.get();
        if budget != 0 {
            let arg = |i: usize| self.stack.peek(arg_count - 1 - i);
            let result = crate::avm2::jit::leaf::call(self.context.gc(), method, || callee.scope(), compiled.num_locals, receiver, arg);
            if let Some(value) = result {
                for _ in 0..=arg_count {
                    let _ = self.pop_stack();
                }
                return Some(Ok(value));
            }
            compiled.leaf.set(budget - 1);
        }
        if crate::rv_stack::exhausted() {
            return None; // The slow way throws.
        }
        let args = self.stack.get_args(arg_count);
        let _ = self.pop_stack();
        Some(self.jit_run(compiled, method, callee.scope(), callee.super_class_obj, receiver, args))
    }

    /// `push` of a `Vector` or an `Array` with one element that is of the
    /// right type already. `None` (with nothing done) for anything else.
    fn jit_push_element(&mut self, object: Object<'gc>, method: Method<'gc>) -> Option<Result<Value<'gc>, Error<'gc>>> {
        use crate::avm2::globals::{array, vector};
        const VECTOR_PUSH: NativeMethodImpl = vector::push;
        const ARRAY_PUSH: NativeMethodImpl = array::push;

        let MethodKind::Native { native_method, .. } = method.method_kind() else { return None };
        let native_method = *native_method as usize;
        let element = self.stack.peek(0);
        let length = if native_method == VECTOR_PUSH as usize {
            object.as_vector_storage_mut(self.gc())?.push_fitting(element)?
        } else if native_method == ARRAY_PUSH as usize {
            let mut array = object.as_array_storage_mut(self.gc())?;
            array.push(element);
            array.length()
        } else {
            return None;
        };
        let _ = self.pop_stack();
        let _ = self.pop_stack();
        Some(Ok(length.into()))
    }

    /// Runs a compiled method. Missing arguments must have default values.
    #[inline(always)]
    fn jit_run(
        &mut self,
        compiled: &'static crate::avm2::jit::Compiled,
        method: Method<'gc>,
        outer: ScopeChain<'gc>,
        bound_superclass_object: Option<ClassObject<'gc>>,
        receiver: Value<'gc>,
        args: FunctionArgs<'_, 'gc>,
    ) -> Result<Value<'gc>, Error<'gc>> {
        let stack = self.context.avm2.stack;
        let mut act = Activation {
            num_locals: compiled.num_locals,
            outer,
            caller_domain: Some(outer.domain()),
            caller_movie: CallerMovie::Unit(method.translation_unit()),
            bound_superclass_object,
            stack: stack.get_sized_frame(compiled.num_locals, compiled.frame_size),
            scope_depth: self.context.avm2.scope_stack.len(),
            is_interpreter: method.is_interpreted(),
            context: &mut *self.context,
        };
        act.push_stack(receiver);
        for (i, param) in method.resolved_param_config().iter().enumerate() {
            let arg = if i < args.len() { args.get_at(i) } else { param.default_value.unwrap_or(Value::Undefined) };
            let arg = match param.param_type {
                None => arg,
                Some(class) => match arg.coerce_to_type(&mut act, class) {
                    Ok(arg) => arg,
                    Err(error) => {
                        act.cleanup();
                        return Err(error);
                    }
                },
            };
            act.push_stack(arg);
        }
        act.reset_stack();
        let mc = act.gc();
        act.context.avm2.push_call(mc, method);
        let result = crate::avm2::jit::execute(&mut act, method, compiled);
        act.cleanup();
        act.context.avm2.pop_call(mc);
        result
    }

    /// `new` for a class whose constructor is compiled: what `Value::construct`
    /// does for it. `None` (with nothing done) for anything else. Box2D makes
    /// thousands of vectors per frame.
    #[inline(always)]
    fn jit_fast_construct(&mut self, ctor: Value<'gc>, arg_count: u32) -> Option<Result<Value<'gc>, Error<'gc>>> {
        let arg_count = arg_count as usize;
        let Value::Object(Object::ClassObject(class)) = ctor else { return None };
        let method = class.init_method()?;
        let compiled = crate::avm2::jit::compiled(method)?;
        let params = method.resolved_param_config();
        if compiled.fast_params? < arg_count
            || params[arg_count..].iter().any(|p| p.default_value.is_none())
            || class.custom_constructor().is_some()
            || crate::rv_stack::exhausted()
        {
            return None;
        }

        let object = match class.instance_allocator()(class, self) {
            Ok(object) => object,
            Err(error) => return Some(Err(error)),
        };
        let instance = Value::from(object);
        let arg = |i: usize| {
            if i < arg_count {
                self.stack.peek(arg_count - 1 - i)
            } else {
                params[i].default_value.unwrap_or(Value::Undefined)
            }
        };
        let budget = compiled.leaf.get();
        if let Some(list) = &compiled.assignments {
            // Slots it already filled when it gives up are filled again.
            if crate::avm2::jit::leaf::assign(self.context.gc(), list, method, object, arg).is_some() {
                for _ in 0..=arg_count {
                    let _ = self.pop_stack();
                }
                return Some(Ok(instance));
            }
        } else if budget != 0 {
            let scope = || class.instance_scope();
            if crate::avm2::jit::leaf::call(self.context.gc(), method, scope, compiled.num_locals, instance, arg).is_some() {
                for _ in 0..=arg_count {
                    let _ = self.pop_stack();
                }
                return Some(Ok(instance));
            }
            compiled.leaf.set(budget - 1);
        }
        let args = self.stack.get_args(arg_count);
        let _ = self.pop_stack();
        let result = self.jit_run(compiled, method, class.instance_scope(), class.superclass_object(), instance, args);
        Some(result.map(|_| instance))
    }

    /// `super(...)`: nothing to do for `Object`, and a compiled constructor
    /// is run directly.
    pub(crate) fn jit_construct_super(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::ConstructSuper { num_args } = *op else { unreachable!("not ConstructSuper") };
        let arg_count = num_args as usize;
        let receiver = self.stack.peek(arg_count);
        if let (Some(class), Value::Object(_)) = (self.bound_superclass_object, receiver) {
            if arg_count == 0 && class == self.avm2().classes().object {
                let _ = self.pop_stack();
                return Ok(());
            }
            if let Some((method, compiled)) = class.init_method().and_then(|m| Some((m, crate::avm2::jit::compiled(m)?))) {
                if compiled.fast_params == Some(arg_count) && !crate::rv_stack::exhausted() {
                    let args = self.stack.get_args(arg_count);
                    let _ = self.pop_stack();
                    let scope = class.instance_scope();
                    return self.jit_run(compiled, method, scope, class.superclass_object(), receiver, args).map(|_| ());
                }
            }
        }
        self.op_construct_super(num_args)
    }

    /// `CallMethod`.
    #[inline(always)]
    pub(crate) fn jit_watch_call(&mut self, compiled: &crate::avm2::jit::Compiled, ip: u32, op: &Op<'gc>) {
        let Op::CallMethod { index, num_args, .. } = *op else { unreachable!("not CallMethod") };
        let receiver = self.stack.peek(num_args as usize);
        crate::avm2::jit::watch(self, compiled, ip, receiver, index);
    }

    pub(crate) fn jit_call_method_op(&mut self, op: &Op<'gc>) -> Result<(), Error<'gc>> {
        let Op::CallMethod { index, num_args, push_return_value } = *op else { unreachable!("not CallMethod") };
        match self.jit_fast_call(index, num_args) {
            Some(result) => {
                let value = result?;
                if push_return_value {
                    self.push_stack(value);
                }
                Ok(())
            }
            None => self.op_call_method(index, num_args, push_return_value),
        }
    }
}
