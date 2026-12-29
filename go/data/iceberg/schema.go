// Package iceberg projects Invariant's canonical protobuf data schema into an
// official Apache Iceberg schema.
package iceberg

import (
	"encoding/json"
	"errors"
	"fmt"
	"math"

	iceberglib "github.com/apache/iceberg-go"
	datav1 "github.com/jim-technologies/invariantprotocol/go/gen/invariant/data/v1"
)

// Iceberg reserves the highest 200 signed 32-bit IDs.
const maxFieldID = math.MaxInt32 - 200

// FormatVersion selects the target Apache Iceberg table format specification.
type FormatVersion int

const (
	// FormatV2 targets Apache Iceberg format version 2: microsecond UTC
	// timestamps (timestamptz) and no format-v3 column defaults.
	FormatV2 FormatVersion = 2

	// FormatV3 targets Apache Iceberg format version 3: nanosecond UTC
	// timestamps (timestamptz_ns) and initial-default/write-default
	// properties for implicit protobuf defaults.
	FormatV3 FormatVersion = 3
)

// Options configures Apache Iceberg schema projection.
// The zero value defaults to FormatV3.
type Options struct {
	FormatVersion FormatVersion
}

// Schema maps a canonical dataset to an Iceberg format-v3 schema. Timestamp
// nanoseconds and non-null protobuf defaults require callers to create a
// format-v3 table. Use SchemaWithOptions with FormatV2 for Iceberg v2 tables.
func Schema(dataset *datav1.DatasetSchema) (*iceberglib.Schema, []*datav1.MappingDiagnostic, error) {
	return SchemaWithOptions(dataset, Options{FormatVersion: FormatV3})
}

// SchemaWithOptions maps a canonical dataset to an Iceberg schema for the
// selected Iceberg format version (2 or 3).
func SchemaWithOptions(
	dataset *datav1.DatasetSchema,
	opts Options,
) (*iceberglib.Schema, []*datav1.MappingDiagnostic, error) {
	if dataset == nil {
		return nil, nil, errors.New("iceberg: nil dataset schema")
	}
	formatVersion, err := resolveFormatVersion(opts.FormatVersion)
	if err != nil {
		return nil, nil, err
	}
	if err := validateFieldIDs(dataset); err != nil {
		return nil, nil, err
	}

	fields := make([]iceberglib.NestedField, 0, len(dataset.GetFields()))
	diagnostics := make([]*datav1.MappingDiagnostic, 0, len(dataset.GetFields()))
	for _, field := range dataset.GetFields() {
		mapped, fieldDiagnostics, err := mapField(field, field.GetName(), formatVersion)
		if err != nil {
			return nil, diagnostics, err
		}
		fields = append(fields, mapped)
		diagnostics = append(diagnostics, fieldDiagnostics...)
	}
	return iceberglib.NewSchema(0, fields...), diagnostics, nil
}

func resolveFormatVersion(version FormatVersion) (FormatVersion, error) {
	switch version {
	case 0, FormatV3:
		return FormatV3, nil
	case FormatV2:
		return FormatV2, nil
	default:
		return 0, fmt.Errorf("iceberg: unsupported format version %d; expected 2 or 3", version)
	}
}

// JSON returns Iceberg's canonical JSON representation for a schema.
func JSON(schema *iceberglib.Schema) ([]byte, error) {
	if schema == nil {
		return nil, errors.New("iceberg: nil schema")
	}
	encoded, err := json.Marshal(schema)
	if err != nil {
		return nil, fmt.Errorf("iceberg: encode schema JSON: %w", err)
	}
	return encoded, nil
}

// JSONWithDescription returns Iceberg's canonical JSON representation for a
// schema, attaching a non-empty dataset description as top-level "doc"
// metadata. When description is empty, the output is identical to JSON(schema).
func JSONWithDescription(schema *iceberglib.Schema, description string) ([]byte, error) {
	if schema == nil {
		return nil, errors.New("iceberg: nil schema")
	}
	if description == "" {
		return JSON(schema)
	}
	ids := schema.IdentifierFieldIDs
	if ids == nil {
		ids = []int{}
	}
	fields := schema.Fields()
	if fields == nil {
		fields = []iceberglib.NestedField{}
	}
	encoded, err := json.Marshal(struct {
		Type               string                   `json:"type"`
		Doc                string                   `json:"doc,omitempty"`
		Fields             []iceberglib.NestedField `json:"fields"`
		ID                 int                      `json:"schema-id"`
		IdentifierFieldIDs []int                    `json:"identifier-field-ids"`
	}{
		Type:               "struct",
		Doc:                description,
		Fields:             fields,
		ID:                 schema.ID,
		IdentifierFieldIDs: ids,
	})
	if err != nil {
		return nil, fmt.Errorf("iceberg: encode schema JSON: %w", err)
	}
	return encoded, nil
}

func mapField(field *datav1.Field, path string, formatVersion FormatVersion) (iceberglib.NestedField, []*datav1.MappingDiagnostic, error) {
	if field == nil || field.GetType() == nil {
		return iceberglib.NestedField{}, nil, fmt.Errorf("iceberg: field %q has no logical type", path)
	}

	mappedType, children, compatibility, message, err := mapType(field.GetType(), path, formatVersion)
	if err != nil {
		return iceberglib.NestedField{}, children, err
	}
	diagnostic := &datav1.MappingDiagnostic{
		FieldPath:     path,
		Compatibility: compatibility,
		Message:       message,
	}
	if field.GetOneof() != "" {
		diagnostic.Message += fmt.Sprintf("; Iceberg does not enforce mutual exclusivity for oneof %q", field.GetOneof())
		if diagnostic.Compatibility == datav1.MappingCompatibility_MAPPING_COMPATIBILITY_LOSSLESS {
			diagnostic.Compatibility = datav1.MappingCompatibility_MAPPING_COMPATIBILITY_RANGE_WIDENED
		}
	}

	initialDefault, writeDefault, err := fieldDefaults(field, path, formatVersion)
	if err != nil {
		return iceberglib.NestedField{}, children, err
	}
	required := !field.GetNullable()
	if list := field.GetType().GetList(); list != nil && list.GetFixedLength() != 0 {
		// Iceberg has no fixed-cardinality list or valid non-empty default for
		// historical rows. Optional-without-default is the only additive-safe
		// schema shape; publishers still validate against SchemaBundle.
		required = false
	}
	return iceberglib.NestedField{
		ID:             int(field.GetStableId()),
		Name:           field.GetName(),
		Required:       required,
		Doc:            field.GetDescription(),
		Type:           mappedType,
		InitialDefault: initialDefault,
		WriteDefault:   writeDefault,
	}, append([]*datav1.MappingDiagnostic{diagnostic}, children...), nil
}

// fieldDefaults returns Iceberg's format-v3 defaults where protobuf has a
// canonical value for an absent field, while omitting defaults for format v2.
// Presence invariants are still validated for both format versions.
func fieldDefaults(field *datav1.Field, path string, formatVersion FormatVersion) (any, any, error) {
	initialDefault, writeDefault, err := v3FieldDefaults(field, path)
	if err != nil {
		return nil, nil, err
	}
	if formatVersion == FormatV2 {
		return nil, nil, nil
	}
	return initialDefault, writeDefault, nil
}

func v3FieldDefaults(field *datav1.Field, path string) (any, any, error) {
	switch field.GetPresence() {
	case datav1.Presence_PRESENCE_IMPLICIT:
		if field.GetNullable() {
			return nil, nil, fmt.Errorf("iceberg: implicit protobuf field %q cannot be nullable", path)
		}
		value, err := implicitDefault(field.GetType(), path)
		if err != nil {
			return nil, nil, err
		}
		return value, value, nil
	case datav1.Presence_PRESENCE_REPEATED:
		if field.GetNullable() || field.GetType().GetList() == nil {
			return nil, nil, fmt.Errorf("iceberg: repeated protobuf field %q must be a non-null list", path)
		}
		if field.GetType().GetList().GetFixedLength() != 0 {
			return nil, nil, nil
		}
		initial := []any{}
		return initial, []any{}, nil
	case datav1.Presence_PRESENCE_MAP:
		if field.GetNullable() || field.GetType().GetMap() == nil {
			return nil, nil, fmt.Errorf("iceberg: protobuf map field %q must be a non-null map", path)
		}
		initial := map[string]any{"keys": []any{}, "values": []any{}}
		return initial, map[string]any{"keys": []any{}, "values": []any{}}, nil
	case datav1.Presence_PRESENCE_REQUIRED:
		return nil, nil, fmt.Errorf(
			"iceberg: required protobuf field %q has no safe canonical value for historical rows; use an implicit scalar/enum, repeated/map, or presence-bearing optional field",
			path,
		)
	case datav1.Presence_PRESENCE_EXPLICIT, datav1.Presence_PRESENCE_ONEOF:
		if !field.GetNullable() {
			return nil, nil, fmt.Errorf("iceberg: presence-bearing protobuf field %q must be nullable", path)
		}
		return nil, nil, nil
	case datav1.Presence_PRESENCE_NOT_APPLICABLE:
		if field.GetSyntheticRole() == datav1.SyntheticRole_SYNTHETIC_ROLE_PROTO_FIELD {
			return nil, nil, fmt.Errorf("iceberg: protobuf field %q has no presence semantics", path)
		}
		return nil, nil, nil
	default:
		return nil, nil, fmt.Errorf("iceberg: field %q has unspecified protobuf presence", path)
	}
}

// implicitDefault uses JSON-compatible Go values so Iceberg's official schema
// JSON round-trips without changing numeric or binary representations.
func implicitDefault(dataType *datav1.DataType, path string) (any, error) {
	if dataType == nil {
		return nil, fmt.Errorf("iceberg: implicit protobuf field %q has no logical type", path)
	}
	switch kind := dataType.GetKind().(type) {
	case *datav1.DataType_Primitive:
		switch kind.Primitive.GetKind() {
		case datav1.PrimitiveKind_PRIMITIVE_KIND_DOUBLE,
			datav1.PrimitiveKind_PRIMITIVE_KIND_FLOAT,
			datav1.PrimitiveKind_PRIMITIVE_KIND_INT64,
			datav1.PrimitiveKind_PRIMITIVE_KIND_INT32,
			datav1.PrimitiveKind_PRIMITIVE_KIND_FIXED32,
			datav1.PrimitiveKind_PRIMITIVE_KIND_UINT32,
			datav1.PrimitiveKind_PRIMITIVE_KIND_SFIXED32,
			datav1.PrimitiveKind_PRIMITIVE_KIND_SFIXED64,
			datav1.PrimitiveKind_PRIMITIVE_KIND_SINT32,
			datav1.PrimitiveKind_PRIMITIVE_KIND_SINT64:
			return float64(0), nil
		case datav1.PrimitiveKind_PRIMITIVE_KIND_UINT64,
			datav1.PrimitiveKind_PRIMITIVE_KIND_FIXED64:
			// These protobuf types map to decimal(20, 0), whose Iceberg JSON
			// single-value representation is a decimal string.
			return "0", nil
		case datav1.PrimitiveKind_PRIMITIVE_KIND_BOOL:
			return false, nil
		case datav1.PrimitiveKind_PRIMITIVE_KIND_STRING,
			datav1.PrimitiveKind_PRIMITIVE_KIND_BYTES:
			// Iceberg's empty hex string is also protobuf's empty bytes value.
			return "", nil
		default:
			return nil, fmt.Errorf("iceberg: implicit protobuf field %q has unsupported primitive kind %s", path, kind.Primitive.GetKind())
		}
	case *datav1.DataType_Enum:
		if len(kind.Enum.GetValues()) == 0 {
			return nil, fmt.Errorf("iceberg: implicit protobuf enum field %q has no declared values", path)
		}
		return float64(kind.Enum.GetValues()[0].GetNumber()), nil
	case *datav1.DataType_Decimal, *datav1.DataType_Uuid, *datav1.DataType_FixedBytes, *datav1.DataType_Date:
		return nil, fmt.Errorf("iceberg: implicit protobuf field %q has a refined logical type without a valid implicit value; use explicit presence", path)
	default:
		return nil, fmt.Errorf("iceberg: implicit protobuf field %q is not a scalar or enum", path)
	}
}

func mapType(dataType *datav1.DataType, path string, formatVersion FormatVersion) (iceberglib.Type, []*datav1.MappingDiagnostic, datav1.MappingCompatibility, string, error) {
	switch kind := dataType.GetKind().(type) {
	case *datav1.DataType_Primitive:
		mapped, compatibility, message, err := mapPrimitive(kind.Primitive.GetKind())
		if err != nil {
			return nil, nil, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_UNSUPPORTED, "", fmt.Errorf("iceberg: field %q: %w", path, err)
		}
		return mapped, nil, compatibility, message, nil
	case *datav1.DataType_Enum:
		if kind.Enum.GetClosed() {
			return iceberglib.PrimitiveTypes.Int32, nil,
				datav1.MappingCompatibility_MAPPING_COMPATIBILITY_RANGE_WIDENED,
				"closed protobuf enum numbers map to unconstrained Iceberg int; the column admits undeclared values", nil
		}
		return iceberglib.PrimitiveTypes.Int32, nil,
			datav1.MappingCompatibility_MAPPING_COMPATIBILITY_LOSSLESS,
			"open protobuf enum numbers map losslessly to Iceberg int", nil
	case *datav1.DataType_Struct:
		fields := make([]iceberglib.NestedField, 0, len(kind.Struct.GetFields()))
		var diagnostics []*datav1.MappingDiagnostic
		for _, child := range kind.Struct.GetFields() {
			mapped, childDiagnostics, err := mapField(child, joinPath(path, child.GetName()), formatVersion)
			if err != nil {
				return nil, diagnostics, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_UNSUPPORTED, "", err
			}
			fields = append(fields, mapped)
			diagnostics = append(diagnostics, childDiagnostics...)
		}
		return &iceberglib.StructType{FieldList: fields}, diagnostics,
			datav1.MappingCompatibility_MAPPING_COMPATIBILITY_LOSSLESS,
			"protobuf message maps to an Iceberg struct", nil
	case *datav1.DataType_List:
		element := kind.List.GetElement()
		mapped, diagnostics, err := mapField(element, path+"[]", formatVersion)
		if err != nil {
			return nil, diagnostics, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_UNSUPPORTED, "", err
		}
		compatibility := datav1.MappingCompatibility_MAPPING_COMPATIBILITY_LOSSLESS
		message := "protobuf repeated field maps to an Iceberg list with a distinct element ID"
		if kind.List.GetFixedLength() != 0 {
			compatibility = datav1.MappingCompatibility_MAPPING_COMPATIBILITY_RANGE_WIDENED
			message = fmt.Sprintf(
				"Iceberg has no fixed-cardinality list: length %d widens to an optional unconstrained list with no default; publishers must validate every value against SchemaBundle",
				kind.List.GetFixedLength(),
			)
		}
		return &iceberglib.ListType{
			ElementID:       mapped.ID,
			Element:         mapped.Type,
			ElementRequired: mapped.Required,
		}, diagnostics, compatibility, message, nil
	case *datav1.DataType_Map:
		key, keyDiagnostics, err := mapField(kind.Map.GetKey(), path+".key", formatVersion)
		if err != nil {
			return nil, keyDiagnostics, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_UNSUPPORTED, "", err
		}
		value, valueDiagnostics, err := mapField(kind.Map.GetValue(), path+".value", formatVersion)
		if err != nil {
			return nil, append(keyDiagnostics, valueDiagnostics...), datav1.MappingCompatibility_MAPPING_COMPATIBILITY_UNSUPPORTED, "", err
		}
		return &iceberglib.MapType{
				KeyID:         key.ID,
				KeyType:       key.Type,
				ValueID:       value.ID,
				ValueType:     value.Type,
				ValueRequired: value.Required,
			}, append(keyDiagnostics, valueDiagnostics...),
			datav1.MappingCompatibility_MAPPING_COMPATIBILITY_LOSSLESS,
			"protobuf map maps to an Iceberg map with distinct key and value IDs", nil
	case *datav1.DataType_Timestamp:
		if kind.Timestamp.GetUnit() != datav1.TimeUnit_TIME_UNIT_NANOSECOND || kind.Timestamp.GetTimezone() != "UTC" {
			return nil, nil, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_UNSUPPORTED, "", fmt.Errorf("iceberg: field %q has unsupported timestamp unit or timezone", path)
		}
		if formatVersion == FormatV2 {
			return iceberglib.PrimitiveTypes.TimestampTz, nil,
				datav1.MappingCompatibility_MAPPING_COMPATIBILITY_PRECISION_REDUCED,
				"Iceberg v2 timestamptz preserves UTC instants across the protobuf Timestamp range but reduces nanoseconds to microseconds; use format version 3 for timestamptz_ns", nil
		}
		return iceberglib.PrimitiveTypes.TimestampTzNs, nil,
			datav1.MappingCompatibility_MAPPING_COMPATIBILITY_RANGE_REDUCED,
			"Iceberg timestamptz_ns preserves UTC nanoseconds but its int64 range is narrower than protobuf Timestamp; it requires Iceberg format v3", nil
	case *datav1.DataType_Duration:
		if kind.Duration.GetUnit() != datav1.TimeUnit_TIME_UNIT_NANOSECOND {
			return nil, nil, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_UNSUPPORTED, "", fmt.Errorf("iceberg: field %q has unsupported duration unit", path)
		}
		return iceberglib.PrimitiveTypes.Int64, nil,
			datav1.MappingCompatibility_MAPPING_COMPATIBILITY_RANGE_REDUCED,
			"Iceberg has no duration type; exact nanoseconds use long, whose int64 range is narrower than protobuf Duration", nil
	case *datav1.DataType_Json:
		return iceberglib.PrimitiveTypes.String, nil,
			datav1.MappingCompatibility_MAPPING_COMPATIBILITY_RANGE_REDUCED,
			fmt.Sprintf(
				"protobuf %s is encoded as RFC 8259 JSON text in an Iceberg string; %s",
				kind.Json.GetKind(), jsonRangeReduction(kind.Json.GetKind()),
			), nil
	case *datav1.DataType_Decimal:
		precision, scale, err := decimalParameters(kind.Decimal)
		if err != nil {
			return nil, nil, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_UNSUPPORTED, "", fmt.Errorf("iceberg: field %q: %w", path, err)
		}
		fieldType, err := iceberglib.DecimalTypeOf(precision, scale)
		if err != nil {
			return nil, nil, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_UNSUPPORTED, "", fmt.Errorf("iceberg: field %q: %w", path, err)
		}
		return fieldType, nil,
			datav1.MappingCompatibility_MAPPING_COMPATIBILITY_REPRESENTATION_CHANGED,
			fmt.Sprintf("canonical decimal text is decoded into Iceberg decimal(%d, %d); precision and scale are preserved but the physical representation changes", precision, scale), nil
	case *datav1.DataType_Uuid:
		if kind.Uuid == nil {
			return nil, nil, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_UNSUPPORTED, "", fmt.Errorf("iceberg: field %q has an invalid UUID logical type", path)
		}
		return iceberglib.PrimitiveTypes.UUID, nil,
			datav1.MappingCompatibility_MAPPING_COMPATIBILITY_REPRESENTATION_CHANGED,
			"canonical UUID text is decoded into Iceberg uuid", nil
	case *datav1.DataType_FixedBytes:
		width, err := fixedByteWidth(kind.FixedBytes)
		if err != nil {
			return nil, nil, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_UNSUPPORTED, "", fmt.Errorf("iceberg: field %q: %w", path, err)
		}
		fieldType, err := iceberglib.FixedTypeOf(width)
		if err != nil {
			return nil, nil, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_UNSUPPORTED, "", fmt.Errorf("iceberg: field %q: %w", path, err)
		}
		return fieldType, nil,
			datav1.MappingCompatibility_MAPPING_COMPATIBILITY_LOSSLESS,
			fmt.Sprintf("exact-width protobuf bytes map losslessly to Iceberg fixed[%d]", width), nil
	case *datav1.DataType_Date:
		if kind.Date == nil {
			return nil, nil, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_UNSUPPORTED, "", fmt.Errorf("iceberg: field %q has an invalid date logical type", path)
		}
		if dataType.GetProtobufType() == "google.type.Date" {
			return iceberglib.PrimitiveTypes.Date, nil,
				datav1.MappingCompatibility_MAPPING_COMPATIBILITY_RANGE_REDUCED,
				"google.type.Date is decoded into Iceberg date; partial dates with zero year, month, or day are not representable", nil
		}
		return iceberglib.PrimitiveTypes.Date, nil,
			datav1.MappingCompatibility_MAPPING_COMPATIBILITY_REPRESENTATION_CHANGED,
			"canonical ISO 8601 date text is decoded into Iceberg date", nil
	default:
		return nil, nil, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_UNSUPPORTED, "", fmt.Errorf("iceberg: field %q has an unspecified logical type", path)
	}
}

func decimalParameters(decimal *datav1.DecimalType) (int, int, error) {
	if decimal == nil || decimal.GetPrecision() == 0 || decimal.GetPrecision() > 38 {
		return 0, 0, errors.New("decimal precision must be between 1 and 38")
	}
	if decimal.GetScale() > decimal.GetPrecision() {
		return 0, 0, errors.New("decimal scale must not exceed precision")
	}
	return int(decimal.GetPrecision()), int(decimal.GetScale()), nil
}

func fixedByteWidth(fixed *datav1.FixedBytesType) (int, error) {
	if fixed == nil || fixed.GetByteLength() == 0 {
		return 0, errors.New("fixed byte length must be positive")
	}
	if fixed.GetByteLength() > math.MaxInt32 {
		return 0, fmt.Errorf("fixed byte length %d exceeds Iceberg's maximum of %d", fixed.GetByteLength(), int64(math.MaxInt32))
	}
	return int(fixed.GetByteLength()), nil
}

func jsonRangeReduction(kind datav1.JsonKind) string {
	switch kind {
	case datav1.JsonKind_JSON_KIND_ANY:
		return "standard protobuf JSON requires each populated Any type URL to resolve to a known message descriptor; embedded Struct, Value, and ListValue numbers must also be finite"
	case datav1.JsonKind_JSON_KIND_STRUCT,
		datav1.JsonKind_JSON_KIND_VALUE,
		datav1.JsonKind_JSON_KIND_LIST_VALUE:
		return "standard protobuf JSON requires Struct, Value, and ListValue numbers to be finite; NaN and infinities are not representable"
	default:
		return "standard protobuf JSON requires an explicitly supported dynamic JSON kind"
	}
}

func mapPrimitive(kind datav1.PrimitiveKind) (iceberglib.Type, datav1.MappingCompatibility, string, error) {
	lossless := datav1.MappingCompatibility_MAPPING_COMPATIBILITY_LOSSLESS
	switch kind {
	case datav1.PrimitiveKind_PRIMITIVE_KIND_DOUBLE:
		return iceberglib.PrimitiveTypes.Float64, lossless, "protobuf double maps losslessly to Iceberg double", nil
	case datav1.PrimitiveKind_PRIMITIVE_KIND_FLOAT:
		return iceberglib.PrimitiveTypes.Float32, lossless, "protobuf float maps losslessly to Iceberg float", nil
	case datav1.PrimitiveKind_PRIMITIVE_KIND_INT64,
		datav1.PrimitiveKind_PRIMITIVE_KIND_SFIXED64,
		datav1.PrimitiveKind_PRIMITIVE_KIND_SINT64:
		return iceberglib.PrimitiveTypes.Int64, lossless, "protobuf signed 64-bit integer maps losslessly to Iceberg long", nil
	case datav1.PrimitiveKind_PRIMITIVE_KIND_UINT64,
		datav1.PrimitiveKind_PRIMITIVE_KIND_FIXED64:
		fieldType, err := iceberglib.DecimalTypeOf(20, 0)
		return fieldType, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_RANGE_WIDENED,
			"protobuf unsigned 64-bit integer maps to Iceberg decimal(20, 0), which contains its full domain", err
	case datav1.PrimitiveKind_PRIMITIVE_KIND_INT32,
		datav1.PrimitiveKind_PRIMITIVE_KIND_SFIXED32,
		datav1.PrimitiveKind_PRIMITIVE_KIND_SINT32:
		return iceberglib.PrimitiveTypes.Int32, lossless, "protobuf signed 32-bit integer maps losslessly to Iceberg int", nil
	case datav1.PrimitiveKind_PRIMITIVE_KIND_FIXED32,
		datav1.PrimitiveKind_PRIMITIVE_KIND_UINT32:
		return iceberglib.PrimitiveTypes.Int64, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_RANGE_WIDENED,
			"protobuf unsigned 32-bit integer widens to Iceberg long", nil
	case datav1.PrimitiveKind_PRIMITIVE_KIND_BOOL:
		return iceberglib.PrimitiveTypes.Bool, lossless, "protobuf bool maps losslessly to Iceberg boolean", nil
	case datav1.PrimitiveKind_PRIMITIVE_KIND_STRING:
		return iceberglib.PrimitiveTypes.String, lossless, "protobuf string maps losslessly to Iceberg string", nil
	case datav1.PrimitiveKind_PRIMITIVE_KIND_BYTES:
		return iceberglib.PrimitiveTypes.Binary, lossless, "protobuf bytes maps losslessly to Iceberg binary", nil
	default:
		return nil, datav1.MappingCompatibility_MAPPING_COMPATIBILITY_UNSUPPORTED, "", fmt.Errorf("unsupported primitive kind %s", kind)
	}
}

func validateFieldIDs(dataset *datav1.DatasetSchema) error {
	seen := make(map[int32]string)
	var visit func(*datav1.Field, string) error
	visit = func(field *datav1.Field, path string) error {
		if field == nil {
			return fmt.Errorf("iceberg: nil field at %q", path)
		}
		if err := claimFieldID(seen, field.GetStableId(), path); err != nil {
			return err
		}
		if field.GetType() == nil {
			return fmt.Errorf("iceberg: field %q has no logical type", path)
		}
		switch kind := field.GetType().GetKind().(type) {
		case *datav1.DataType_Struct:
			for _, child := range kind.Struct.GetFields() {
				if err := visit(child, joinPath(path, child.GetName())); err != nil {
					return err
				}
			}
		case *datav1.DataType_List:
			if err := visit(kind.List.GetElement(), path+"[]"); err != nil {
				return err
			}
		case *datav1.DataType_Map:
			if err := visit(kind.Map.GetKey(), path+".key"); err != nil {
				return err
			}
			if err := visit(kind.Map.GetValue(), path+".value"); err != nil {
				return err
			}
		}
		return nil
	}
	for _, field := range dataset.GetFields() {
		if err := visit(field, field.GetName()); err != nil {
			return err
		}
	}
	for _, retired := range dataset.GetRetiredFields() {
		if retired == nil {
			return errors.New("iceberg: nil retired field")
		}
		if err := claimFieldID(seen, retired.GetStableId(), "retired "+retired.GetIdentity()); err != nil {
			return err
		}
	}
	return nil
}

func claimFieldID(seen map[int32]string, id int32, path string) error {
	if id <= 0 || id > maxFieldID {
		return fmt.Errorf("iceberg: field %q has invalid stable ID %d; IDs must be between 1 and %d", path, id, maxFieldID)
	}
	if previous, ok := seen[id]; ok {
		return fmt.Errorf("iceberg: stable ID %d is shared by %q and %q", id, previous, path)
	}
	seen[id] = path
	return nil
}

func joinPath(parent, child string) string {
	if parent == "" {
		return child
	}
	return parent + "." + child
}
