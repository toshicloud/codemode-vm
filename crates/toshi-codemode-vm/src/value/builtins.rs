//! Intrinsic IDs grouped by dispatch destination. Property lookup translates
//! guest strings once; native calls and resumable drivers only compare IDs.
macro_rules! builtins {
    ($($family:ident { $($id:ident),+ $(,)? })+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub(crate) enum BuiltinId {
            $($($id,)+)+
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum Family {
            $($family,)+
        }

        impl BuiltinId {
            pub(crate) const ALL: &[Self] = &[$($(Self::$id,)+)+];
            pub(crate) const fn family(self) -> Family {
                match self {
                    $($(Self::$id)|+ => Family::$family,)+
                }
            }
        }
    };
}

builtins! {
    Array {
        ArrayAt,
        ArrayConcat,
        ArrayCopyWithin,
        ArrayEntries,
        ArrayEvery,
        ArrayFill,
        ArrayFilter,
        ArrayFind,
        ArrayFindIndex,
        ArrayFindLast,
        ArrayFindLastIndex,
        ArrayFlat,
        ArrayFlatMap,
        ArrayForEach,
        ArrayFrom,
        ArrayFromAsync,
        ArrayIncludes,
        ArrayIndexOf,
        ArrayIsArray,
        ArrayJoin,
        ArrayKeys,
        ArrayLastIndexOf,
        ArrayMap,
        ArrayOf,
        ArrayPop,
        ArrayReduce,
        ArrayReduceRight,
        ArrayReverse,
        ArrayShift,
        ArraySlice,
        ArraySome,
        ArraySort,
        ArraySplice,
        ArrayToReversed,
        ArrayToSorted,
        ArrayToSpliced,
        ArrayToString,
        ArrayUnshift,
        ArrayValues,
        ArrayWith,
    }
    Boolean {
        BooleanToString,
        BooleanValueOf,
    }
    Date {
        Date,
        DateUtc,
        DateGetTime,
        DateGetTimezoneOffset,
        DateGetUtcDate,
        DateGetUtcDay,
        DateGetUtcFullYear,
        DateGetUtcHours,
        DateGetUtcMilliseconds,
        DateGetUtcMinutes,
        DateGetUtcMonth,
        DateGetUtcSeconds,
        DateNow,
        DateParse,
        DateToIsoString,
        DateToJson,
        DateToString,
        DateToUtcString,
        DateValueOf,
    }
    Error {
        ErrorIsError,
        ErrorToString,
    }
    Function {
        FunctionApply,
        FunctionBind,
        FunctionCall,
    }
    Host {
        HostFiles,
        HostGrep,
        HostJson,
        HostLines,
        HostNumbered,
        HostSlice,
        HostTake,
        HostToString,
    }
    Iterator {
        Iterator,
        IteratorConcat,
        IteratorDrop,
        IteratorEvery,
        IteratorFilter,
        IteratorFind,
        IteratorFlatMap,
        IteratorForEach,
        IteratorFrom,
        IteratorMap,
        IteratorNext,
        IteratorReduce,
        IteratorSome,
        IteratorTake,
        IteratorToArray,
    }
    Json {
        Json,
        JsonParse,
        JsonStringify,
    }
    Map {
        Map,
        MapClear,
        MapDelete,
        MapEntries,
        MapForEach,
        MapGet,
        MapGetOrInsert,
        MapGetOrInsertComputed,
        MapGroupBy,
        MapHas,
        MapKeys,
        MapSet,
        MapValues,
    }
    Math {
        Math,
        MathAbs,
        MathAcos,
        MathAcosh,
        MathAsin,
        MathAsinh,
        MathAtan,
        MathAtan2,
        MathAtanh,
        MathCbrt,
        MathCeil,
        MathClz32,
        MathCos,
        MathCosh,
        MathExp,
        MathExpm1,
        MathFloor,
        MathFround,
        MathHypot,
        MathImul,
        MathLog,
        MathLog10,
        MathLog1p,
        MathLog2,
        MathMax,
        MathMin,
        MathPow,
        MathRandom,
        MathRound,
        MathSign,
        MathSin,
        MathSinh,
        MathSqrt,
        MathTan,
        MathTanh,
        MathTrunc,
    }
    Number {
        NumberCoerceFinite,
        NumberCoerceNan,
        NumberIsFinite,
        NumberIsInteger,
        NumberIsNan,
        NumberIsSafeInteger,
        NumberParseFloat,
        NumberParseInt,
        NumberToFixed,
        NumberToLocaleString,
        NumberToString,
        NumberValueOf,
    }
    Object {
        Object,
        ObjectAssign,
        ObjectCreate,
        ObjectEntries,
        ObjectFromEntries,
        ObjectGetOwnPropertyDescriptor,
        ObjectGetOwnPropertyNames,
        ObjectGroupBy,
        ObjectHasOwn,
        ObjectHasOwnProperty,
        ObjectIs,
        ObjectKeys,
        ObjectToString,
        ObjectValues,
        Reflect,
        ReflectOwnKeys,
    }
    RegExp {
        RegExp,
        RegExpEscape,
        RegExpExec,
        RegExpTest,
        RegExpToString,
        StringMatch,
        StringMatchAll,
        StringReplace,
        StringReplaceAll,
        StringSearch,
        StringSplit,
    }
    Set {
        Set,
        SetAdd,
        SetClear,
        SetDelete,
        SetDifference,
        SetEntries,
        SetForEach,
        SetHas,
        SetIntersection,
        SetIsDisjointFrom,
        SetIsSubsetOf,
        SetIsSupersetOf,
        SetSymmetricDifference,
        SetUnion,
        SetValues,
    }
    String {
        StringAt,
        StringCharAt,
        StringCharCodeAt,
        StringCodePointAt,
        StringConcat,
        StringEndsWith,
        StringFromCharCode,
        StringFromCodePoint,
        StringIncludes,
        StringIndexOf,
        StringIsWellFormed,
        StringLastIndexOf,
        StringLocaleCompare,
        StringPadEnd,
        StringPadStart,
        StringRaw,
        StringRepeat,
        StringSlice,
        StringStartsWith,
        StringSubstring,
        StringToLowerCase,
        StringToString,
        StringToUpperCase,
        StringToWellFormed,
        StringTrim,
        StringTrimEnd,
        StringTrimStart,
        StringValueOf,
    }
    Encoding {
        TextDecoder,
        TextDecoderDecode,
        TextEncoder,
        TextEncoderEncode,
        Atob,
        Btoa,
        DecodeUri,
        DecodeUriComponent,
        EncodeUri,
        EncodeUriComponent,
    }
    Url {
        Url,
        UrlCanParse,
        UrlToJson,
        UrlToString,
        UrlSearchParams,
        UrlSearchParamsAppend,
        UrlSearchParamsDelete,
        UrlSearchParamsEntries,
        UrlSearchParamsForEach,
        UrlSearchParamsGet,
        UrlSearchParamsGetAll,
        UrlSearchParamsHas,
        UrlSearchParamsKeys,
        UrlSearchParamsSet,
        UrlSearchParamsSort,
        UrlSearchParamsToString,
        UrlSearchParamsValues,
    }
    Uint8Array {
        Uint8Array,
        Uint8ArrayFill,
        Uint8ArrayFromBase64,
        Uint8ArrayFromHex,
        Uint8ArraySet,
        Uint8ArraySlice,
        Uint8ArraySubarray,
        Uint8ArrayToBase64,
        Uint8ArrayToHex,
    }
    StructuredClone {
        StructuredClone,
    }
}
