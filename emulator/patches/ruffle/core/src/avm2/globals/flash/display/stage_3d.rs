use crate::avm2::globals::methods::flash_events_event_dispatcher as event_dispatcher_methods;
use crate::avm2::object::{Context3DObject, EventObject};
use crate::avm2::parameters::ParametersExt;
use crate::avm2::{Activation, Error, Value};
use crate::string::AvmString;
use ruffle_render::backend::Context3DProfile;

const PROFILES_HIGH_TO_LOW: &[(&[u8], Context3DProfile)] = [
    (
        b"standardExtended".as_slice(),
        Context3DProfile::StandardExtended,
    ),
    (b"standard".as_slice(), Context3DProfile::Standard),
    (
        b"standardConstrained".as_slice(),
        Context3DProfile::StandardConstrained,
    ),
    (
        b"baselineExtended".as_slice(),
        Context3DProfile::BaselineExtended,
    ),
    (b"baseline".as_slice(), Context3DProfile::Baseline),
    (
        b"baselineConstrained".as_slice(),
        Context3DProfile::BaselineConstrained,
    ),
]
.as_slice();

pub fn request_context3d_internal<'gc>(
    activation: &mut Activation<'_, 'gc>,
    this: Value<'gc>,
    args: &[Value<'gc>],
) -> Result<Value<'gc>, Error<'gc>> {
    let this_object = this.as_object().unwrap();

    let this_stage3d = this_object.as_stage_3d().unwrap();
    let profiles = args.get_object(activation, 1, "profiles")?;
    let profiles = profiles.as_vector_storage().unwrap();

    let profile = PROFILES_HIGH_TO_LOW
        .iter()
        .find_map(|(profile, profile_enum)| {
            profiles
                .iter()
                .any(|p| {
                    if let Value::String(p) = p {
                        &*p == *profile
                    } else {
                        unreachable!()
                    }
                })
                .then_some(*profile_enum)
        })
        .unwrap();

    if this_stage3d.context3d().is_none() {
        // RuffleVita: like Flash without a GPU it can use, tell the game, which
        // may have another way to draw. Remember it to tell the player, too.
        let context = match activation.context.renderer.create_context3d(profile) {
            Ok(context) => context,
            Err(error) => {
                tracing::warn!("No Context3D: {error}");
                crate::STAGE3D_REFUSED.store(true, std::sync::atomic::Ordering::Relaxed);
                let class = activation.avm2().classes().errorevent;
                let text = "Error #3702: Context3D not available.";
                let text = AvmString::new_utf8(activation.gc(), text);
                let event = EventObject::from_class_and_args(
                    activation,
                    class,
                    &[
                        AvmString::new_utf8(activation.gc(), "error").into(),
                        false.into(),
                        false.into(),
                        text.into(),
                        3702.into(),
                    ],
                );
                this.call_method(
                    event_dispatcher_methods::DISPATCH_EVENT,
                    &[event.into()],
                    activation,
                )?;
                return Ok(Value::Undefined);
            }
        };
        let context3d_obj = Context3DObject::from_context(activation, context, this_stage3d);
        this_stage3d.set_context3d(Some(context3d_obj), activation.gc());

        let event = EventObject::bare_default_event(activation.context, "context3DCreate");

        this.call_method(
            event_dispatcher_methods::DISPATCH_EVENT,
            &[event.into()],
            activation,
        )?;
    }

    Ok(Value::Undefined)
}

pub fn get_context_3d<'gc>(
    _activation: &mut Activation<'_, 'gc>,
    this: Value<'gc>,
    _args: &[Value<'gc>],
) -> Result<Value<'gc>, Error<'gc>> {
    let this = this.as_object().unwrap();

    if let Some(this) = this.as_stage_3d() {
        return Ok(this.context3d().map_or(Value::Null, |obj| obj.into()));
    }
    Ok(Value::Undefined)
}

pub fn get_visible<'gc>(
    _activation: &mut Activation<'_, 'gc>,
    this: Value<'gc>,
    _args: &[Value<'gc>],
) -> Result<Value<'gc>, Error<'gc>> {
    let this = this.as_object().unwrap();

    if let Some(this) = this.as_stage_3d() {
        return Ok(this.visible().into());
    }
    Ok(Value::Undefined)
}

pub fn set_visible<'gc>(
    _activation: &mut Activation<'_, 'gc>,
    this: Value<'gc>,
    args: &[Value<'gc>],
) -> Result<Value<'gc>, Error<'gc>> {
    let this = this.as_object().unwrap();

    if let Some(this) = this.as_stage_3d() {
        this.set_visible(args.get_bool(0));
    }
    Ok(Value::Undefined)
}
