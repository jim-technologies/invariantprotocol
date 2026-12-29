//! Runtime `buf.validate` (protovalidate) request validation.

#[cfg(feature = "protovalidate")]
mod enabled {
    use crate::descriptor::ParsedDescriptor;
    use prost::{Message, Name};
    use prost_protovalidate::{Validator, ValidatorOption};
    use prost_reflect::{DescriptorPool, DynamicMessage, MessageDescriptor, ReflectMessage};
    use tonic::Status;

    pub(crate) struct ProtovalidateState {
        pool: DescriptorPool,
        validator: Validator,
    }

    impl ProtovalidateState {
        pub(crate) fn new(parsed: &ParsedDescriptor) -> Result<Self, Status> {
            let pool = build_validation_pool(parsed);
            let input_descriptors: Vec<MessageDescriptor> = parsed
                .services
                .values()
                .flat_map(|service| service.methods.values())
                .filter_map(|method| pool.get_message_by_name(&method.input_type))
                .collect();
            let validator = Validator::with_options(&[
                ValidatorOption::AdditionalDescriptorSetBytes(parsed.raw_fds.clone()),
                ValidatorOption::MessageDescriptors(input_descriptors),
            ]);
            Ok(Self { pool, validator })
        }

        pub(crate) fn validate_dynamic(&self, message: &DynamicMessage) -> Result<(), Status> {
            let result = if message
                .descriptor()
                .parent_pool()
                .get_extension_by_name("buf.validate.field")
                .is_some()
            {
                self.validator.validate(message)
            } else if let Some(desc) = self
                .pool
                .get_message_by_name(message.descriptor().full_name())
            {
                let dynamic = DynamicMessage::decode(desc, message.encode_to_vec().as_slice())
                    .map_err(|error| {
                        Status::invalid_argument(format!("decode request: {error}"))
                    })?;
                self.validator.validate(&dynamic)
            } else {
                self.validator.validate(message)
            };
            result.map_err(Status::from)
        }

        pub(crate) fn validate_typed<M: Message + Name>(&self, message: &M) -> Result<(), Status> {
            let full_name = M::full_name();
            let desc = self.pool.get_message_by_name(&full_name).ok_or_else(|| {
                Status::internal(format!(
                    "missing message descriptor for validation: {full_name}"
                ))
            })?;
            let dynamic = DynamicMessage::decode(desc, message.encode_to_vec().as_slice())
                .map_err(|error| Status::invalid_argument(format!("decode request: {error}")))?;
            self.validator.validate(&dynamic).map_err(Status::from)
        }
    }

    fn build_validation_pool(parsed: &ParsedDescriptor) -> DescriptorPool {
        if parsed
            .pool
            .get_extension_by_name("buf.validate.field")
            .is_some()
        {
            return parsed.pool.clone();
        }
        let mut merged = prost_protovalidate::types::DESCRIPTOR_POOL.clone();
        if merged
            .decode_file_descriptor_set(parsed.raw_fds.as_slice())
            .is_ok()
        {
            return merged;
        }
        parsed.pool.clone()
    }
}

#[cfg(not(feature = "protovalidate"))]
mod disabled {
    use crate::descriptor::ParsedDescriptor;
    use prost::{Message, Name};
    use prost_reflect::DynamicMessage;
    use tonic::Status;

    pub(crate) struct ProtovalidateState;

    impl ProtovalidateState {
        pub(crate) fn new(_parsed: &ParsedDescriptor) -> Result<Self, Status> {
            Err(Status::unimplemented(
                "protovalidate feature is not enabled",
            ))
        }

        pub(crate) fn validate_dynamic(&self, _message: &DynamicMessage) -> Result<(), Status> {
            Ok(())
        }

        pub(crate) fn validate_typed<M: Message + Name>(&self, _message: &M) -> Result<(), Status> {
            Ok(())
        }
    }
}

#[cfg(not(feature = "protovalidate"))]
pub(crate) use disabled::ProtovalidateState;
#[cfg(feature = "protovalidate")]
pub(crate) use enabled::ProtovalidateState;
