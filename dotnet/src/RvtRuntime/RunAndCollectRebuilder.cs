#if NET48
using System;
using System.Collections.Generic;
using System.Collections.Immutable;
using System.IO;
using System.Linq;
using System.Reflection;
using System.Reflection.Emit;
using System.Reflection.Metadata;
using System.Reflection.Metadata.Ecma335;
using System.Reflection.PortableExecutable;

namespace RvtHarness.Runtime
{
    public sealed class RunAndCollectRebuilder
    {
        private static readonly OpCode[] SingleByteOpCodes = new OpCode[256];
        private static readonly OpCode[] MultiByteOpCodes = new OpCode[256];

        static RunAndCollectRebuilder()
        {
            foreach (var field in typeof(OpCodes).GetFields(BindingFlags.Public | BindingFlags.Static))
            {
                if (field.FieldType != typeof(OpCode)) continue;
                var op = (OpCode)field.GetValue(null)!;
                ushort val = (ushort)op.Value;
                if (val < 0x100)
                {
                    SingleByteOpCodes[val] = op;
                }
                else if ((val & 0xFF00) == 0xFE00)
                {
                    MultiByteOpCodes[val & 0xFF] = op;
                }
            }
        }

        private readonly PEReader _peReader;
        private readonly MetadataReader _md;
        private readonly IReadOnlyList<Assembly> _sessionAssemblies;
        private readonly AssemblyBuilder _asmBuilder;
        private readonly ModuleBuilder _modBuilder;

        private readonly Dictionary<TypeDefinitionHandle, TypeBuilder> _typeBuilders =
            new Dictionary<TypeDefinitionHandle, TypeBuilder>();
        private readonly Dictionary<TypeDefinitionHandle, GenericTypeParameterBuilder[]> _typeGenericParams =
            new Dictionary<TypeDefinitionHandle, GenericTypeParameterBuilder[]>();
        private readonly Dictionary<FieldDefinitionHandle, FieldBuilder> _fieldBuilders =
            new Dictionary<FieldDefinitionHandle, FieldBuilder>();
        private readonly Dictionary<MethodDefinitionHandle, MethodBase> _methodBuilders =
            new Dictionary<MethodDefinitionHandle, MethodBase>();
        private readonly Dictionary<MethodDefinitionHandle, GenericTypeParameterBuilder[]> _methodGenericParams =
            new Dictionary<MethodDefinitionHandle, GenericTypeParameterBuilder[]>();
        private readonly Dictionary<TypeReferenceHandle, Type> _resolvedTypeRefs =
            new Dictionary<TypeReferenceHandle, Type>();
        private readonly Dictionary<TypeBuilder, TypeDefinitionHandle> _builderToHandle =
            new Dictionary<TypeBuilder, TypeDefinitionHandle>();
        private readonly HashSet<TypeDefinitionHandle> _rvaHelperTypes =
            new HashSet<TypeDefinitionHandle>();

        private RunAndCollectRebuilder(PEReader peReader, IReadOnlyList<Assembly>? sessionAssemblies)
        {
            _peReader = peReader;
            _md = peReader.GetMetadataReader();
            _sessionAssemblies = sessionAssemblies ?? Array.Empty<Assembly>();

            var asmDef = _md.GetAssemblyDefinition();
            var nameStr = _md.GetString(asmDef.Name);
            var uniqueName = $"{nameStr}_rc_{Guid.NewGuid():N}";
            var asmName = new AssemblyName(uniqueName) { Version = asmDef.Version };

            _asmBuilder = AppDomain.CurrentDomain.DefineDynamicAssembly(
                asmName,
                AssemblyBuilderAccess.RunAndCollect);
            _modBuilder = _asmBuilder.DefineDynamicModule(uniqueName);
        }

        public static Assembly Rebuild(byte[] peBytes, IReadOnlyList<Assembly>? sessionAssemblies = null)
        {
            if (peBytes == null || peBytes.Length == 0)
                throw new ArgumentException("Empty PE bytes.", nameof(peBytes));

            using var stream = new MemoryStream(peBytes, writable: false);
            using var peReader = new PEReader(stream);
            var rebuilder = new RunAndCollectRebuilder(peReader, sessionAssemblies);
            return rebuilder.Execute();
        }

        private Assembly Execute()
        {
            DefineAllTypes();

            ConfigureTypeHierarchy();

            DefineAllMembers();

            ApplyCustomAttributes();

            EmitAllMethodBodies();

            FinalizeAllTypes();

            return _asmBuilder;
        }

        private void DefineAllTypes()
        {
            foreach (var handle in _md.TypeDefinitions)
            {
                var td = _md.GetTypeDefinition(handle);
                if (td.IsNested) continue;
                var name = _md.GetString(td.Name);
                if (name == "<Module>") continue;

                DefineTypeRecursive(handle, declaringBuilder: null);
            }
        }

        private void DefineTypeRecursive(TypeDefinitionHandle handle, TypeBuilder? declaringBuilder)
        {
            var td = _md.GetTypeDefinition(handle);
            var name = _md.GetString(td.Name);
            var ns = _md.GetString(td.Namespace);
            var fullName = string.IsNullOrEmpty(ns) ? name : $"{ns}.{name}";
            var attrs = td.Attributes;

            var layout = td.GetLayout();
            bool hasExplicitSize = !layout.IsDefault && (layout.Size > 0 || layout.PackingSize > 0);
            PackingSize packing = layout.PackingSize > 0 ? (PackingSize)layout.PackingSize : PackingSize.Unspecified;

            TypeBuilder tb;
            if (declaringBuilder == null)
            {
                tb = hasExplicitSize
                    ? _modBuilder.DefineType(fullName, attrs, null, packing, layout.Size)
                    : _modBuilder.DefineType(fullName, attrs);
            }
            else
            {
                tb = hasExplicitSize
                    ? declaringBuilder.DefineNestedType(name, attrs, null, packing, layout.Size)
                    : declaringBuilder.DefineNestedType(name, attrs);
            }

            _typeBuilders[handle] = tb;
            _builderToHandle[tb] = handle;

            var allGpHandles = td.GetGenericParameters();
            var fullTypeGps = Array.Empty<GenericTypeParameterBuilder>();
            if (allGpHandles.Count > 0)
            {
                var gpNames = new string[allGpHandles.Count];
                for (int i = 0; i < allGpHandles.Count; i++)
                {
                    var gp = _md.GetGenericParameter(allGpHandles[i]);
                    gpNames[i] = _md.GetString(gp.Name);
                }
                fullTypeGps = tb.DefineGenericParameters(gpNames);
            }

            _typeGenericParams[handle] = fullTypeGps;

            foreach (var nestedHandle in td.GetNestedTypes())
            {
                DefineTypeRecursive(nestedHandle, tb);
            }
        }

        private void ConfigureTypeHierarchy()
        {
            foreach (var kv in _typeBuilders)
            {
                var handle = kv.Key;
                var tb = kv.Value;
                var td = _md.GetTypeDefinition(handle);
                var gctx = new GenericContext(_typeGenericParams[handle], Array.Empty<Type>());

                if (!td.BaseType.IsNil)
                {
                    var baseType = ResolveTypeEntity(td.BaseType, gctx);
                    tb.SetParent(baseType);
                }

                foreach (var ifaceHandle in td.GetInterfaceImplementations())
                {
                    var ifaceImpl = _md.GetInterfaceImplementation(ifaceHandle);
                    var ifaceType = ResolveTypeEntity(ifaceImpl.Interface, gctx);
                    tb.AddInterfaceImplementation(ifaceType);
                }

                var gpHandles = td.GetGenericParameters();
                var gpBuilders = _typeGenericParams[handle];
                for (int i = 0; i < gpHandles.Count; i++)
                {
                    ApplyGenericParameterConstraints(gpHandles[i], gpBuilders[i], gctx);
                }
            }
        }

        private void ApplyGenericParameterConstraints(
            GenericParameterHandle gpHandle,
            GenericTypeParameterBuilder gpb,
            GenericContext gctx)
        {
            var gp = _md.GetGenericParameter(gpHandle);
            gpb.SetGenericParameterAttributes(gp.Attributes);

            var ifaceConstraints = new List<Type>();
            foreach (var cHandle in gp.GetConstraints())
            {
                var constraint = _md.GetGenericParameterConstraint(cHandle);
                var cType = ResolveTypeEntity(constraint.Type, gctx);
                if (cType.IsInterface)
                    ifaceConstraints.Add(cType);
                else
                    gpb.SetBaseTypeConstraint(cType);
            }
            if (ifaceConstraints.Count > 0)
                gpb.SetInterfaceConstraints(ifaceConstraints.ToArray());
        }

        private void DefineAllMembers()
        {
            var provider = new SigTypeProvider(this);

            foreach (var kv in _typeBuilders)
            {
                var handle = kv.Key;
                var tb = kv.Value;
                var td = _md.GetTypeDefinition(handle);
                var gctx = new GenericContext(_typeGenericParams[handle], Array.Empty<Type>());

                foreach (var fHandle in td.GetFields())
                {
                    var fd = _md.GetFieldDefinition(fHandle);
                    var fName = _md.GetString(fd.Name);
                    var fAttrs = fd.Attributes;
                    var fType = fd.DecodeSignature(provider, gctx);

                    FieldBuilder fb;
                    if ((fAttrs & FieldAttributes.HasFieldRVA) != 0)
                    {
                        byte[] rvaData = ReadFieldRvaBytes(fd, fType);
                        var cleanAttrs = fAttrs & ~FieldAttributes.HasFieldRVA;
                        fb = tb.DefineInitializedData(fName, rvaData, cleanAttrs);
                    }
                    else
                    {
                        fb = tb.DefineField(fName, fType, fAttrs);
                    }

                    if ((fAttrs & FieldAttributes.HasDefault) != 0)
                    {
                        var constHandle = fd.GetDefaultValue();
                        if (!constHandle.IsNil)
                            fb.SetConstant(ReadConstant(constHandle));
                    }

                    int offset = fd.GetOffset();
                    if (offset >= 0)
                    {
                        fb.SetOffset(offset);
                    }

                    _fieldBuilders[fHandle] = fb;
                }
            }

            foreach (var kv in _typeBuilders)
            {
                var handle = kv.Key;
                var tb = kv.Value;
                var td = _md.GetTypeDefinition(handle);
                var typeGps = _typeGenericParams[handle];

                foreach (var mHandle in td.GetMethods())
                {
                    var md = _md.GetMethodDefinition(mHandle);
                    var mName = _md.GetString(md.Name);
                    var mAttrs = md.Attributes;
                    var implAttrs = md.ImplAttributes;

                    bool isCtor = (mAttrs & MethodAttributes.RTSpecialName) != 0 &&
                                  (mName == ".ctor" || mName == ".cctor");

                    if (isCtor)
                    {
                        var gctx = new GenericContext(typeGps, Array.Empty<Type>());
                        var sig = md.DecodeSignature(provider, gctx);
                        var conv = sig.Header.IsInstance
                            ? CallingConventions.Standard | CallingConventions.HasThis
                            : CallingConventions.Standard;

                        var cb = tb.DefineConstructor(mAttrs, conv, sig.ParameterTypes.ToArray());
                        cb.SetImplementationFlags(implAttrs);
                        DefineParametersForCtor(md, cb);
                        _methodBuilders[mHandle] = cb;
                        _methodGenericParams[mHandle] = Array.Empty<GenericTypeParameterBuilder>();
                    }
                    else
                    {
                        var sigReader = _md.GetBlobReader(md.Signature);
                        var header = sigReader.ReadSignatureHeader();
                        var conv = header.IsInstance
                            ? CallingConventions.Standard | CallingConventions.HasThis
                            : CallingConventions.Standard;

                        var mb = tb.DefineMethod(mName, mAttrs, conv);
                        var mGpHandles = md.GetGenericParameters();
                        GenericTypeParameterBuilder[] mGps = Array.Empty<GenericTypeParameterBuilder>();
                        if (mGpHandles.Count > 0)
                        {
                            var mGpNames = new string[mGpHandles.Count];
                            for (int i = 0; i < mGpHandles.Count; i++)
                                mGpNames[i] = _md.GetString(_md.GetGenericParameter(mGpHandles[i]).Name);
                            mGps = mb.DefineGenericParameters(mGpNames);
                        }

                        var gctx = new GenericContext(typeGps, mGps);
                        var sig = md.DecodeSignature(provider, gctx);
                        mb.SetSignature(
                            sig.ReturnType,
                            null,
                            null,
                            sig.ParameterTypes.ToArray(),
                            null,
                            null);

                        for (int i = 0; i < mGpHandles.Count; i++)
                        {
                            ApplyGenericParameterConstraints(mGpHandles[i], mGps[i], gctx);
                        }

                        mb.SetImplementationFlags(implAttrs);
                        DefineParametersForMethod(md, mb);

                        _methodBuilders[mHandle] = mb;
                        _methodGenericParams[mHandle] = mGps;
                    }
                }
            }

            foreach (var kv in _typeBuilders)
            {
                var handle = kv.Key;
                var tb = kv.Value;
                var td = _md.GetTypeDefinition(handle);
                var gctx = new GenericContext(_typeGenericParams[handle], Array.Empty<Type>());

                foreach (var miHandle in td.GetMethodImplementations())
                {
                    var mi = _md.GetMethodImplementation(miHandle);
                    var bodyMethod = (MethodInfo)ResolveMethodEntity(mi.MethodBody, gctx);
                    var declMethod = (MethodInfo)ResolveMethodEntity(mi.MethodDeclaration, gctx);
                    tb.DefineMethodOverride(bodyMethod, declMethod);
                }
            }

            foreach (var kv in _typeBuilders)
            {
                var handle = kv.Key;
                var tb = kv.Value;
                var td = _md.GetTypeDefinition(handle);
                var gctx = new GenericContext(_typeGenericParams[handle], Array.Empty<Type>());

                foreach (var pHandle in td.GetProperties())
                {
                    var pd = _md.GetPropertyDefinition(pHandle);
                    var pName = _md.GetString(pd.Name);
                    var sig = pd.DecodeSignature(provider, gctx);
                    var pb = tb.DefineProperty(pName, pd.Attributes, sig.ReturnType, sig.ParameterTypes.ToArray());
                    var acc = pd.GetAccessors();
                    if (!acc.Getter.IsNil && _methodBuilders.TryGetValue(acc.Getter, out var getter))
                        pb.SetGetMethod((MethodBuilder)getter);
                    if (!acc.Setter.IsNil && _methodBuilders.TryGetValue(acc.Setter, out var setter))
                        pb.SetSetMethod((MethodBuilder)setter);
                }

                foreach (var eHandle in td.GetEvents())
                {
                    var ed = _md.GetEventDefinition(eHandle);
                    var eName = _md.GetString(ed.Name);
                    var eType = ResolveTypeEntity(ed.Type, gctx);
                    var eb = tb.DefineEvent(eName, ed.Attributes, eType);
                    var acc = ed.GetAccessors();
                    if (!acc.Adder.IsNil && _methodBuilders.TryGetValue(acc.Adder, out var adder))
                        eb.SetAddOnMethod((MethodBuilder)adder);
                    if (!acc.Remover.IsNil && _methodBuilders.TryGetValue(acc.Remover, out var remover))
                        eb.SetRemoveOnMethod((MethodBuilder)remover);
                    if (!acc.Raiser.IsNil && _methodBuilders.TryGetValue(acc.Raiser, out var raiser))
                        eb.SetRaiseMethod((MethodBuilder)raiser);
                }
            }
        }

        private byte[] ReadFieldRvaBytes(FieldDefinition fd, Type fieldType)
        {
            int rva = fd.GetRelativeVirtualAddress();
            int size = 0;

            if (fieldType is TypeBuilder tb && _builderToHandle.TryGetValue(tb, out var ftdHandle))
            {
                var ftd = _md.GetTypeDefinition(ftdHandle);
                size = ftd.GetLayout().Size;
            }
            else if (fieldType == typeof(byte) || fieldType == typeof(sbyte) || fieldType == typeof(bool)) size = 1;
            else if (fieldType == typeof(short) || fieldType == typeof(ushort) || fieldType == typeof(char)) size = 2;
            else if (fieldType == typeof(int) || fieldType == typeof(uint) || fieldType == typeof(float)) size = 4;
            else if (fieldType == typeof(long) || fieldType == typeof(ulong) || fieldType == typeof(double)) size = 8;

            if (size <= 0) size = 1;
            var block = _peReader.GetSectionData(rva);
            var reader = block.GetReader(0, size);
            return reader.ReadBytes(size);
        }

        private void DefineParametersForCtor(MethodDefinition md, ConstructorBuilder cb)
        {
            foreach (var pHandle in md.GetParameters())
            {
                var p = _md.GetParameter(pHandle);
                if (p.SequenceNumber == 0) continue;
                var pb = cb.DefineParameter(p.SequenceNumber, p.Attributes, _md.GetString(p.Name));
                if ((p.Attributes & ParameterAttributes.HasDefault) != 0)
                {
                    var c = p.GetDefaultValue();
                    if (!c.IsNil) pb.SetConstant(ReadConstant(c));
                }
                ApplyCustomAttributesTo(p.GetCustomAttributes(), pb.SetCustomAttribute);
            }
        }

        private void DefineParametersForMethod(MethodDefinition md, MethodBuilder mb)
        {
            foreach (var pHandle in md.GetParameters())
            {
                var p = _md.GetParameter(pHandle);
                var pb = mb.DefineParameter(p.SequenceNumber, p.Attributes, _md.GetString(p.Name));
                if ((p.Attributes & ParameterAttributes.HasDefault) != 0)
                {
                    var c = p.GetDefaultValue();
                    if (!c.IsNil) pb.SetConstant(ReadConstant(c));
                }
                ApplyCustomAttributesTo(p.GetCustomAttributes(), pb.SetCustomAttribute);
            }
        }

        private object? ReadConstant(ConstantHandle handle)
        {
            var c = _md.GetConstant(handle);
            var br = _md.GetBlobReader(c.Value);
            return c.TypeCode switch
            {
                ConstantTypeCode.Boolean => br.ReadBoolean(),
                ConstantTypeCode.Char => br.ReadChar(),
                ConstantTypeCode.SByte => br.ReadSByte(),
                ConstantTypeCode.Byte => br.ReadByte(),
                ConstantTypeCode.Int16 => br.ReadInt16(),
                ConstantTypeCode.UInt16 => br.ReadUInt16(),
                ConstantTypeCode.Int32 => br.ReadInt32(),
                ConstantTypeCode.UInt32 => br.ReadUInt32(),
                ConstantTypeCode.Int64 => br.ReadInt64(),
                ConstantTypeCode.UInt64 => br.ReadUInt64(),
                ConstantTypeCode.Single => br.ReadSingle(),
                ConstantTypeCode.Double => br.ReadDouble(),
                ConstantTypeCode.String => br.ReadUTF16(br.Length),
                ConstantTypeCode.NullReference => null,
                _ => null
            };
        }

        private void ApplyCustomAttributes()
        {
            foreach (var kv in _typeBuilders)
            {
                var td = _md.GetTypeDefinition(kv.Key);
                ApplyCustomAttributesTo(td.GetCustomAttributes(), kv.Value.SetCustomAttribute);
            }
            foreach (var kv in _fieldBuilders)
            {
                var fd = _md.GetFieldDefinition(kv.Key);
                ApplyCustomAttributesTo(fd.GetCustomAttributes(), kv.Value.SetCustomAttribute);
            }
            foreach (var kv in _methodBuilders)
            {
                var md = _md.GetMethodDefinition(kv.Key);
                if (kv.Value is MethodBuilder mb)
                    ApplyCustomAttributesTo(md.GetCustomAttributes(), mb.SetCustomAttribute);
                else if (kv.Value is ConstructorBuilder cb)
                    ApplyCustomAttributesTo(md.GetCustomAttributes(), cb.SetCustomAttribute);
            }
        }

        private void ApplyCustomAttributesTo(
            CustomAttributeHandleCollection handles,
            Action<CustomAttributeBuilder> apply)
        {
            var attrProvider = new CustomAttrTypeProvider(this);
            foreach (var caHandle in handles)
            {
                try
                {
                    var ca = _md.GetCustomAttribute(caHandle);
                    var ctorBase = ResolveMethodEntity(ca.Constructor, GenericContext.Empty);
                    if (ctorBase is not ConstructorInfo ctor) continue;

                    var declFullName = ctor.DeclaringType?.FullName ?? string.Empty;
                    if (declFullName.StartsWith("System.Security.Permissions.", StringComparison.Ordinal))
                        continue;

                    var decoded = ca.DecodeValue(attrProvider);
                    var ctorArgs = decoded.FixedArguments.Select(ConvertAttrArgValue).ToArray();

                    var propInfos = new List<PropertyInfo>();
                    var propVals = new List<object?>();
                    var fieldInfos = new List<FieldInfo>();
                    var fieldVals = new List<object?>();

                    foreach (var named in decoded.NamedArguments)
                    {
                        var val = ConvertAttrArgValue(named.Value, named.Type);
                        if (named.Kind == CustomAttributeNamedArgumentKind.Property)
                        {
                            var pi = ctor.DeclaringType?.GetProperty(named.Name!, BindingFlags.Public | BindingFlags.Instance);
                            if (pi != null && pi.CanWrite)
                            {
                                propInfos.Add(pi);
                                propVals.Add(val);
                            }
                        }
                        else if (named.Kind == CustomAttributeNamedArgumentKind.Field)
                        {
                            var fi = ctor.DeclaringType?.GetField(named.Name!, BindingFlags.Public | BindingFlags.Instance);
                            if (fi != null)
                            {
                                fieldInfos.Add(fi);
                                fieldVals.Add(val);
                            }
                        }
                    }

                    var cab = new CustomAttributeBuilder(
                        ctor,
                        ctorArgs,
                        propInfos.ToArray(),
                        propVals.ToArray(),
                        fieldInfos.ToArray(),
                        fieldVals.ToArray());
                    apply(cab);
                }
                catch
                {
                }
            }
        }

        private static object? ConvertAttrArgValue(CustomAttributeTypedArgument<Type> arg)
        {
            return ConvertAttrArgValue(arg.Value, arg.Type);
        }

        private static object? ConvertAttrArgValue(object? val, Type targetType)
        {
            if (val is ImmutableArray<CustomAttributeTypedArgument<Type>> arr)
            {
                var elemType = targetType.IsArray ? targetType.GetElementType()! : typeof(object);
                var typedArr = Array.CreateInstance(elemType, arr.Length);
                for (int i = 0; i < arr.Length; i++)
                {
                    typedArr.SetValue(ConvertAttrArgValue(arr[i]), i);
                }
                return typedArr;
            }
            return val;
        }

        private void EmitAllMethodBodies()
        {
            foreach (var kv in _typeBuilders)
            {
                var tHandle = kv.Key;
                var td = _md.GetTypeDefinition(tHandle);
                var typeGps = _typeGenericParams[tHandle];

                foreach (var mHandle in td.GetMethods())
                {
                    var md = _md.GetMethodDefinition(mHandle);
                    if (md.RelativeVirtualAddress == 0) continue;
                    if ((md.ImplAttributes & MethodImplAttributes.Runtime) != 0) continue;

                    var member = _methodBuilders[mHandle];
                    ILGenerator il = member is MethodBuilder mb
                        ? mb.GetILGenerator()
                        : ((ConstructorBuilder)member).GetILGenerator();

                    var gctx = new GenericContext(typeGps, _methodGenericParams[mHandle]);
                    var body = _peReader.GetMethodBody(md.RelativeVirtualAddress);
                    EmitMethodBody(il, body, gctx);
                }
            }
        }

        private sealed class DecodedInstruction
        {
            public int Offset;
            public int NextOffset;
            public OpCode OpCode;
            public long IntOperand;
            public double FloatOperand;
            public int TokenOperand;
            public int[]? SwitchTargets;
        }

        private sealed class ExceptionGroup
        {
            public int TryOffset;
            public int TryEnd;
            public int GroupEnd;
            public List<ExceptionRegion> Regions = new List<ExceptionRegion>();
        }

        private void EmitMethodBody(ILGenerator il, MethodBodyBlock body, GenericContext gctx)
        {
            var locals = new List<LocalBuilder>();
            if (!body.LocalSignature.IsNil)
            {
                var localSig = _md.GetStandaloneSignature(body.LocalSignature);
                var localTypes = localSig.DecodeLocalSignature(new LocalPinSigProvider(this), gctx);
                for (int i = 0; i < localTypes.Length; i++)
                {
                    if (localTypes[i] is PinnedTypeWrapper ptw)
                        locals.Add(il.DeclareLocal(ptw.Unwrapped, pinned: true));
                    else
                        locals.Add(il.DeclareLocal(localTypes[i], pinned: false));
                }
            }

            var ilReader = body.GetILReader();
            var instructions = DecodeInstructions(ilReader);

            var groups = BuildExceptionGroups(body.ExceptionRegions);

            var outerLabels = new Dictionary<int, Label>();
            var innerLabels = new Dictionary<int, Label>();
            var tryStartOffsets = new HashSet<int>(groups.Select(g => g.TryOffset));

            Label GetOrCreateLabel(Dictionary<int, Label> map, int offset)
            {
                if (!map.TryGetValue(offset, out var lbl))
                {
                    lbl = il.DefineLabel();
                    map[offset] = lbl;
                }
                return lbl;
            }

            foreach (var ins in instructions)
            {
                switch (ins.OpCode.OperandType)
                {
                    case OperandType.ShortInlineBrTarget:
                    case OperandType.InlineBrTarget:
                        int target = (int)ins.IntOperand;
                        if (tryStartOffsets.Contains(target) && IsInsideTryStartingAt(ins.Offset, target, groups))
                            GetOrCreateLabel(innerLabels, target);
                        else
                            GetOrCreateLabel(outerLabels, target);
                        break;
                    case OperandType.InlineSwitch:
                        foreach (var st in ins.SwitchTargets!)
                        {
                            if (tryStartOffsets.Contains(st) && IsInsideTryStartingAt(ins.Offset, st, groups))
                                GetOrCreateLabel(innerLabels, st);
                            else
                                GetOrCreateLabel(outerLabels, st);
                        }
                        break;
                }
            }

            var activeStack = new Stack<ExceptionGroup>();

            var groupsByTryStart = groups
                .GroupBy(g => g.TryOffset)
                .ToDictionary(
                    g => g.Key,
                    g => g.OrderByDescending(x => x.GroupEnd).ThenByDescending(x => x.TryEnd).ToList());

            foreach (var ins in instructions)
            {
                int off = ins.Offset;

                while (activeStack.Count > 0 && activeStack.Peek().GroupEnd == off)
                {
                    activeStack.Pop();
                    il.EndExceptionBlock();
                }

                if (activeStack.Count > 0)
                {
                    var top = activeStack.Peek();
                    foreach (var reg in top.Regions)
                    {
                        if (reg.Kind == ExceptionRegionKind.Filter && reg.FilterOffset == off)
                        {
                            il.BeginExceptFilterBlock();
                            break;
                        }
                        if (reg.HandlerOffset == off)
                        {
                            switch (reg.Kind)
                            {
                                case ExceptionRegionKind.Catch:
                                    var catchType = ResolveTypeEntity(reg.CatchType, gctx);
                                    il.BeginCatchBlock(catchType);
                                    break;
                                case ExceptionRegionKind.Filter:
                                    il.BeginCatchBlock(null);
                                    break;
                                case ExceptionRegionKind.Finally:
                                    il.BeginFinallyBlock();
                                    break;
                                case ExceptionRegionKind.Fault:
                                    il.BeginFaultBlock();
                                    break;
                            }
                            break;
                        }
                    }
                }

                if (outerLabels.TryGetValue(off, out var outerLbl))
                {
                    il.MarkLabel(outerLbl);
                }

                if (groupsByTryStart.TryGetValue(off, out var starting))
                {
                    foreach (var grp in starting)
                    {
                        il.BeginExceptionBlock();
                        activeStack.Push(grp);
                    }
                }

                if (innerLabels.TryGetValue(off, out var innerLbl))
                {
                    il.MarkLabel(innerLbl);
                }

                if (ins.OpCode == OpCodes.Endfinally || ins.OpCode == OpCodes.Endfilter)
                {
                    continue;
                }

                if ((ins.OpCode == OpCodes.Leave || ins.OpCode == OpCodes.Leave_S) && activeStack.Count > 0)
                {
                    var top = activeStack.Peek();
                    int target = (int)ins.IntOperand;
                    bool atTryEnd = ins.NextOffset == top.TryEnd;
                    bool atHandlerEnd = top.Regions.Any(r => ins.NextOffset == r.HandlerOffset + r.HandlerLength);
                    if (target == top.GroupEnd && (atTryEnd || atHandlerEnd))
                    {
                        continue;
                    }
                }

                EmitSingleInstruction(il, ins, locals, outerLabels, innerLabels, tryStartOffsets, groups, gctx);
            }

            while (activeStack.Count > 0)
            {
                activeStack.Pop();
                il.EndExceptionBlock();
            }

            if (instructions.Count > 0)
            {
                int endOff = instructions[instructions.Count - 1].NextOffset;
                if (outerLabels.TryGetValue(endOff, out var endLbl))
                    il.MarkLabel(endLbl);
            }
        }

        private static bool IsInsideTryStartingAt(int srcOffset, int targetOffset, List<ExceptionGroup> groups)
        {
            foreach (var g in groups)
            {
                if (g.TryOffset == targetOffset && srcOffset >= g.TryOffset && srcOffset < g.TryEnd)
                    return true;
            }
            return false;
        }

        private static List<ExceptionGroup> BuildExceptionGroups(ImmutableArray<ExceptionRegion> regions)
        {
            var map = new Dictionary<(int TryOff, int TryLen), ExceptionGroup>();
            foreach (var r in regions)
            {
                var key = (r.TryOffset, r.TryLength);
                if (!map.TryGetValue(key, out var grp))
                {
                    grp = new ExceptionGroup
                    {
                        TryOffset = r.TryOffset,
                        TryEnd = r.TryOffset + r.TryLength,
                        GroupEnd = r.HandlerOffset + r.HandlerLength
                    };
                    map[key] = grp;
                }
                grp.Regions.Add(r);
                int hEnd = r.HandlerOffset + r.HandlerLength;
                if (hEnd > grp.GroupEnd) grp.GroupEnd = hEnd;
            }

            foreach (var grp in map.Values)
            {
                grp.Regions.Sort((a, b) => a.HandlerOffset.CompareTo(b.HandlerOffset));
            }
            return map.Values.ToList();
        }

        private static List<DecodedInstruction> DecodeInstructions(BlobReader reader)
        {
            var list = new List<DecodedInstruction>();
            while (reader.RemainingBytes > 0)
            {
                int offset = reader.Offset;
                byte b = reader.ReadByte();
                OpCode op = b == 0xFE
                    ? MultiByteOpCodes[reader.ReadByte()]
                    : SingleByteOpCodes[b];

                var ins = new DecodedInstruction { Offset = offset, OpCode = op };
                switch (op.OperandType)
                {
                    case OperandType.InlineNone:
                        break;
                    case OperandType.ShortInlineBrTarget:
                        {
                            sbyte delta = reader.ReadSByte();
                            ins.IntOperand = reader.Offset + delta;
                            break;
                        }
                    case OperandType.InlineBrTarget:
                        {
                            int delta = reader.ReadInt32();
                            ins.IntOperand = reader.Offset + delta;
                            break;
                        }
                    case OperandType.ShortInlineI:
                        ins.IntOperand = op == OpCodes.Ldc_I4_S ? reader.ReadSByte() : reader.ReadByte();
                        break;
                    case OperandType.InlineI:
                        ins.IntOperand = reader.ReadInt32();
                        break;
                    case OperandType.InlineI8:
                        ins.IntOperand = reader.ReadInt64();
                        break;
                    case OperandType.ShortInlineR:
                        ins.FloatOperand = reader.ReadSingle();
                        break;
                    case OperandType.InlineR:
                        ins.FloatOperand = reader.ReadDouble();
                        break;
                    case OperandType.ShortInlineVar:
                        ins.IntOperand = reader.ReadByte();
                        break;
                    case OperandType.InlineVar:
                        ins.IntOperand = reader.ReadUInt16();
                        break;
                    case OperandType.InlineString:
                    case OperandType.InlineType:
                    case OperandType.InlineField:
                    case OperandType.InlineMethod:
                    case OperandType.InlineTok:
                    case OperandType.InlineSig:
                        ins.TokenOperand = reader.ReadInt32();
                        break;
                    case OperandType.InlineSwitch:
                        {
                            int count = reader.ReadInt32();
                            var deltas = new int[count];
                            for (int i = 0; i < count; i++) deltas[i] = reader.ReadInt32();
                            int baseOff = reader.Offset;
                            var targets = new int[count];
                            for (int i = 0; i < count; i++) targets[i] = baseOff + deltas[i];
                            ins.SwitchTargets = targets;
                            break;
                        }
                    default:
                        throw new NotSupportedException($"Unsupported IL operand type {op.OperandType} for {op.Name}.");
                }
                ins.NextOffset = reader.Offset;
                list.Add(ins);
            }
            return list;
        }

        private void EmitSingleInstruction(
            ILGenerator il,
            DecodedInstruction ins,
            List<LocalBuilder> locals,
            Dictionary<int, Label> outerLabels,
            Dictionary<int, Label> innerLabels,
            HashSet<int> tryStartOffsets,
            List<ExceptionGroup> groups,
            GenericContext gctx)
        {
            var op = ins.OpCode;
            switch (op.OperandType)
            {
                case OperandType.InlineNone:
                    il.Emit(op);
                    break;

                case OperandType.ShortInlineBrTarget:
                case OperandType.InlineBrTarget:
                    {
                        int target = (int)ins.IntOperand;
                        var lbl = (tryStartOffsets.Contains(target) && IsInsideTryStartingAt(ins.Offset, target, groups))
                            ? innerLabels[target]
                            : outerLabels[target];
                        il.Emit(WidenBranchOpCode(op), lbl);
                        break;
                    }

                case OperandType.InlineSwitch:
                    {
                        var labels = new Label[ins.SwitchTargets!.Length];
                        for (int i = 0; i < labels.Length; i++)
                        {
                            int st = ins.SwitchTargets[i];
                            labels[i] = (tryStartOffsets.Contains(st) && IsInsideTryStartingAt(ins.Offset, st, groups))
                                ? innerLabels[st]
                                : outerLabels[st];
                        }
                        il.Emit(OpCodes.Switch, labels);
                        break;
                    }

                case OperandType.ShortInlineI:
                    if (op == OpCodes.Ldc_I4_S)
                        il.Emit(op, (sbyte)ins.IntOperand);
                    else
                        il.Emit(op, (byte)ins.IntOperand);
                    break;

                case OperandType.InlineI:
                    il.Emit(op, (int)ins.IntOperand);
                    break;

                case OperandType.InlineI8:
                    il.Emit(op, ins.IntOperand);
                    break;

                case OperandType.ShortInlineR:
                    il.Emit(op, (float)ins.FloatOperand);
                    break;

                case OperandType.InlineR:
                    il.Emit(op, ins.FloatOperand);
                    break;

                case OperandType.ShortInlineVar:
                case OperandType.InlineVar:
                    EmitVarInstruction(il, op, (int)ins.IntOperand, locals);
                    break;

                case OperandType.InlineString:
                    {
                        var usHandle = MetadataTokens.UserStringHandle(ins.TokenOperand);
                        il.Emit(op, _md.GetUserString(usHandle));
                        break;
                    }

                case OperandType.InlineType:
                    {
                        var handle = MetadataTokens.EntityHandle(ins.TokenOperand);
                        var type = ResolveTypeEntity(handle, gctx);
                        il.Emit(op, type);
                        break;
                    }

                case OperandType.InlineField:
                    {
                        var handle = MetadataTokens.EntityHandle(ins.TokenOperand);
                        var field = ResolveFieldEntity(handle, gctx);
                        il.Emit(op, field);
                        break;
                    }

                case OperandType.InlineMethod:
                    {
                        var handle = MetadataTokens.EntityHandle(ins.TokenOperand);
                        var method = ResolveMethodEntity(handle, gctx);
                        if (method is ConstructorInfo ci)
                            il.Emit(op, ci);
                        else
                            il.Emit(op, (MethodInfo)method);
                        break;
                    }

                case OperandType.InlineTok:
                    {
                        var handle = MetadataTokens.EntityHandle(ins.TokenOperand);
                        switch (handle.Kind)
                        {
                            case HandleKind.TypeDefinition:
                            case HandleKind.TypeReference:
                            case HandleKind.TypeSpecification:
                                il.Emit(op, ResolveTypeEntity(handle, gctx));
                                break;
                            case HandleKind.FieldDefinition:
                                il.Emit(op, ResolveFieldEntity(handle, gctx));
                                break;
                            case HandleKind.MethodDefinition:
                            case HandleKind.MethodSpecification:
                                EmitMethodToken(il, op, ResolveMethodEntity(handle, gctx));
                                break;
                            case HandleKind.MemberReference:
                                var mr = _md.GetMemberReference((MemberReferenceHandle)handle);
                                if (mr.GetKind() == MemberReferenceKind.Field)
                                    il.Emit(op, ResolveFieldEntity(handle, gctx));
                                else
                                    EmitMethodToken(il, op, ResolveMethodEntity(handle, gctx));
                                break;
                            default:
                                throw new NotSupportedException($"Unsupported ldtoken handle kind {handle.Kind}.");
                        }
                        break;
                    }

                default:
                    throw new NotSupportedException($"Unsupported opcode {op.Name} ({op.OperandType}).");
            }
        }

        private static void EmitMethodToken(ILGenerator il, OpCode op, MethodBase mb)
        {
            if (mb is ConstructorInfo ci) il.Emit(op, ci);
            else il.Emit(op, (MethodInfo)mb);
        }

        private static void EmitVarInstruction(ILGenerator il, OpCode op, int index, List<LocalBuilder> locals)
        {
            if (op == OpCodes.Ldloc_S || op == OpCodes.Ldloc)
                il.Emit(OpCodes.Ldloc, locals[index]);
            else if (op == OpCodes.Stloc_S || op == OpCodes.Stloc)
                il.Emit(OpCodes.Stloc, locals[index]);
            else if (op == OpCodes.Ldloca_S || op == OpCodes.Ldloca)
                il.Emit(OpCodes.Ldloca, locals[index]);
            else if (op == OpCodes.Ldarg_S)
                il.Emit(OpCodes.Ldarg, (short)index);
            else if (op == OpCodes.Starg_S)
                il.Emit(OpCodes.Starg, (short)index);
            else if (op == OpCodes.Ldarga_S)
                il.Emit(OpCodes.Ldarga, (short)index);
            else
                il.Emit(op, (short)index);
        }

        private static OpCode WidenBranchOpCode(OpCode op)
        {
            if (op == OpCodes.Br_S) return OpCodes.Br;
            if (op == OpCodes.Brfalse_S) return OpCodes.Brfalse;
            if (op == OpCodes.Brtrue_S) return OpCodes.Brtrue;
            if (op == OpCodes.Beq_S) return OpCodes.Beq;
            if (op == OpCodes.Bge_S) return OpCodes.Bge;
            if (op == OpCodes.Bgt_S) return OpCodes.Bgt;
            if (op == OpCodes.Ble_S) return OpCodes.Ble;
            if (op == OpCodes.Blt_S) return OpCodes.Blt;
            if (op == OpCodes.Bne_Un_S) return OpCodes.Bne_Un;
            if (op == OpCodes.Bge_Un_S) return OpCodes.Bge_Un;
            if (op == OpCodes.Bgt_Un_S) return OpCodes.Bgt_Un;
            if (op == OpCodes.Ble_Un_S) return OpCodes.Ble_Un;
            if (op == OpCodes.Blt_Un_S) return OpCodes.Blt_Un;
            if (op == OpCodes.Leave_S) return OpCodes.Leave;
            return op;
        }

        private void FinalizeAllTypes()
        {
            var created = new HashSet<TypeDefinitionHandle>();

            void EnsureCreated(TypeDefinitionHandle h)
            {
                if (!created.Add(h)) return;
                if (!_typeBuilders.TryGetValue(h, out var tb)) return;
                var td = _md.GetTypeDefinition(h);

                if (td.IsNested)
                    EnsureCreated(td.GetDeclaringType());

                if (!td.BaseType.IsNil && td.BaseType.Kind == HandleKind.TypeDefinition)
                    EnsureCreated((TypeDefinitionHandle)td.BaseType);

                foreach (var iface in td.GetInterfaceImplementations())
                {
                    var ii = _md.GetInterfaceImplementation(iface);
                    if (ii.Interface.Kind == HandleKind.TypeDefinition)
                        EnsureCreated((TypeDefinitionHandle)ii.Interface);
                }

                foreach (var fHandle in td.GetFields())
                {
                    var fb = _fieldBuilders[fHandle];
                    if (fb.FieldType is TypeBuilder ftb && _builderToHandle.TryGetValue(ftb, out var fh))
                    {
                        EnsureCreated(fh);
                    }
                }

                if (!tb.IsCreated())
                    tb.CreateType();
            }

            foreach (var h in _typeBuilders.Keys.ToList())
            {
                EnsureCreated(h);
            }
        }

        private Type ResolveTypeEntity(EntityHandle handle, GenericContext gctx)
        {
            switch (handle.Kind)
            {
                case HandleKind.TypeDefinition:
                    return _typeBuilders[(TypeDefinitionHandle)handle];
                case HandleKind.TypeReference:
                    return ResolveTypeRef((TypeReferenceHandle)handle);
                case HandleKind.TypeSpecification:
                    {
                        var ts = _md.GetTypeSpecification((TypeSpecificationHandle)handle);
                        return ts.DecodeSignature(new SigTypeProvider(this), gctx);
                    }
                default:
                    throw new NotSupportedException($"Unexpected type handle kind: {handle.Kind}");
            }
        }

        private Type ResolveTypeRef(TypeReferenceHandle handle)
        {
            if (_resolvedTypeRefs.TryGetValue(handle, out var cached))
                return cached;

            var tr = _md.GetTypeReference(handle);
            var name = _md.GetString(tr.Name);
            var ns = _md.GetString(tr.Namespace);
            var fullName = string.IsNullOrEmpty(ns) ? name : $"{ns}.{name}";

            Type? resolved = null;
            if (tr.ResolutionScope.Kind == HandleKind.TypeReference)
            {
                var outer = ResolveTypeRef((TypeReferenceHandle)tr.ResolutionScope);
                resolved = outer.GetNestedType(name, BindingFlags.Public | BindingFlags.NonPublic);
            }
            else
            {
                string? targetAsmName = null;
                if (tr.ResolutionScope.Kind == HandleKind.AssemblyReference)
                {
                    var ar = _md.GetAssemblyReference((AssemblyReferenceHandle)tr.ResolutionScope);
                    targetAsmName = _md.GetString(ar.Name);
                }

                for (int i = _sessionAssemblies.Count - 1; i >= 0 && resolved == null; i--)
                {
                    resolved = _sessionAssemblies[i].GetType(fullName, throwOnError: false);
                }

                var loaded = AppDomain.CurrentDomain.GetAssemblies();
                if (resolved == null && !string.IsNullOrEmpty(targetAsmName))
                {
                    foreach (var asm in loaded)
                    {
                        if (string.Equals(asm.GetName().Name, targetAsmName, StringComparison.OrdinalIgnoreCase))
                        {
                            resolved = asm.GetType(fullName, throwOnError: false);
                            if (resolved != null) break;
                        }
                    }
                }

                if (resolved == null)
                {
                    foreach (var asm in loaded)
                    {
                        resolved = asm.GetType(fullName, throwOnError: false);
                        if (resolved != null) break;
                    }
                }

                if (resolved == null && !string.IsNullOrEmpty(targetAsmName))
                {
                    try
                    {
                        var asm = Assembly.Load(targetAsmName);
                        resolved = asm?.GetType(fullName, throwOnError: false);
                    }
                    catch { }
                }
            }

            if (resolved == null)
                throw new TypeLoadException($"RunAndCollectRebuilder could not resolve external type '{fullName}'.");

            _resolvedTypeRefs[handle] = resolved;
            return resolved;
        }

        private FieldInfo ResolveFieldEntity(EntityHandle handle, GenericContext gctx)
        {
            if (handle.Kind == HandleKind.FieldDefinition)
                return _fieldBuilders[(FieldDefinitionHandle)handle];

            if (handle.Kind == HandleKind.MemberReference)
            {
                var mr = _md.GetMemberReference((MemberReferenceHandle)handle);
                var name = _md.GetString(mr.Name);
                var declaringType = ResolveTypeEntity(mr.Parent, gctx);

                if (declaringType is TypeBuilder tb && _builderToHandle.TryGetValue(tb, out var tdh))
                {
                    return FindFieldOnTypeDef(tdh, name);
                }

                if (declaringType.IsGenericType && ContainsUnbakedType(declaringType))
                {
                    var openDef = declaringType.GetGenericTypeDefinition();
                    FieldInfo openField = openDef is TypeBuilder openTb && _builderToHandle.TryGetValue(openTb, out var openTdh)
                        ? FindFieldOnTypeDef(openTdh, name)
                        : openDef.GetField(name, BindingFlags.Public | BindingFlags.NonPublic | BindingFlags.Instance | BindingFlags.Static | BindingFlags.DeclaredOnly)
                          ?? throw new MissingFieldException(openDef.FullName, name);
                    return TypeBuilder.GetField(declaringType, openField);
                }

                return declaringType.GetField(
                           name,
                           BindingFlags.Public | BindingFlags.NonPublic | BindingFlags.Instance | BindingFlags.Static)
                       ?? throw new MissingFieldException(declaringType.FullName, name);
            }

            throw new NotSupportedException($"Unexpected field handle kind: {handle.Kind}");
        }

        private FieldBuilder FindFieldOnTypeDef(TypeDefinitionHandle tdh, string name)
        {
            var td = _md.GetTypeDefinition(tdh);
            foreach (var fh in td.GetFields())
            {
                if (_md.GetString(_md.GetFieldDefinition(fh).Name) == name)
                    return _fieldBuilders[fh];
            }
            throw new MissingFieldException(_md.GetString(td.Name), name);
        }

        private MethodBase ResolveMethodEntity(EntityHandle handle, GenericContext gctx)
        {
            switch (handle.Kind)
            {
                case HandleKind.MethodDefinition:
                    return _methodBuilders[(MethodDefinitionHandle)handle];

                case HandleKind.MethodSpecification:
                    {
                        var ms = _md.GetMethodSpecification((MethodSpecificationHandle)handle);
                        var genericMethod = (MethodInfo)ResolveMethodEntity(ms.Method, gctx);
                        var typeArgs = ms.DecodeSignature(new SigTypeProvider(this), gctx).ToArray();
                        return genericMethod.MakeGenericMethod(typeArgs);
                    }

                case HandleKind.MemberReference:
                    return ResolveMemberRefMethod((MemberReferenceHandle)handle, gctx);

                default:
                    throw new NotSupportedException($"Unexpected method handle kind: {handle.Kind}");
            }
        }

        private MethodBase ResolveMemberRefMethod(MemberReferenceHandle handle, GenericContext gctx)
        {
            var mr = _md.GetMemberReference(handle);
            var name = _md.GetString(mr.Name);
            var declaringType = ResolveTypeEntity(mr.Parent, gctx);

            if (declaringType.IsArray)
            {
                var sig = mr.DecodeMethodSignature(new SigTypeProvider(this), gctx);
                if (name == ".ctor")
                {
                    return declaringType.GetConstructor(sig.ParameterTypes.ToArray())
                           ?? throw new MissingMethodException(declaringType.FullName, name);
                }
                return declaringType.GetMethod(name, sig.ParameterTypes.ToArray())
                       ?? throw new MissingMethodException(declaringType.FullName, name);
            }

            bool isConstructedGeneric = declaringType.IsGenericType && !declaringType.IsGenericTypeDefinition;
            Type openType = isConstructedGeneric ? declaringType.GetGenericTypeDefinition() : declaringType;

            Type[] openTypeParams = openType.IsGenericTypeDefinition ? openType.GetGenericArguments() : Array.Empty<Type>();
            if (openType is TypeBuilder openTbForGps && _builderToHandle.TryGetValue(openTbForGps, out var openTdhForGps))
            {
                openTypeParams = _typeGenericParams[openTdhForGps];
            }

            var openMethodSig = mr.DecodeMethodSignature(
                new MemberRefMatchSigProvider(this),
                new GenericContext(openTypeParams, Array.Empty<Type>()));

            MethodBase? matchedOpen = FindMatchingMethodOnType(openType, name, openMethodSig);
            if (matchedOpen == null)
            {
                throw new MissingMethodException(
                    declaringType.FullName,
                    $"{name}({string.Join(", ", openMethodSig.ParameterTypes.Select(t => t.Name))})");
            }

            if (!isConstructedGeneric)
                return matchedOpen;

            if (ContainsUnbakedType(declaringType))
            {
                if (matchedOpen is ConstructorInfo openCtor)
                    return TypeBuilder.GetConstructor(declaringType, openCtor);
                return TypeBuilder.GetMethod(declaringType, (MethodInfo)matchedOpen);
            }

            int token = matchedOpen.MetadataToken;
            const BindingFlags allFlags = BindingFlags.Public | BindingFlags.NonPublic |
                                          BindingFlags.Instance | BindingFlags.Static | BindingFlags.DeclaredOnly;
            if (matchedOpen is ConstructorInfo)
            {
                foreach (var c in declaringType.GetConstructors(allFlags))
                    if (c.MetadataToken == token) return c;
            }
            else
            {
                foreach (var m in declaringType.GetMethods(allFlags))
                    if (m.MetadataToken == token) return m;
            }

            return FindMatchingMethodOnType(declaringType, name, openMethodSig)
                   ?? throw new MissingMethodException(declaringType.FullName, name);
        }

        private MethodBase? FindMatchingMethodOnType(
            Type targetType,
            string name,
            MethodSignature<Type> sig)
        {
            if (targetType is TypeBuilder tb && _builderToHandle.TryGetValue(tb, out var tdh))
            {
                var td = _md.GetTypeDefinition(tdh);
                var provider = new MemberRefMatchSigProvider(this);
                var typeGps = _typeGenericParams[tdh];

                foreach (var mh in td.GetMethods())
                {
                    var md = _md.GetMethodDefinition(mh);
                    if (_md.GetString(md.Name) != name) continue;
                    var candSig = md.DecodeSignature(provider, new GenericContext(typeGps, Array.Empty<Type>()));
                    if (SignaturesMatch(candSig, sig))
                        return _methodBuilders[mh];
                }
                return null;
            }

            const BindingFlags flags = BindingFlags.Public | BindingFlags.NonPublic |
                                       BindingFlags.Instance | BindingFlags.Static | BindingFlags.DeclaredOnly;

            Type? cur = targetType;
            while (cur != null)
            {
                IEnumerable<MethodBase> candidates = (name == ".ctor" || name == ".cctor")
                    ? (IEnumerable<MethodBase>)cur.GetConstructors(flags)
                    : cur.GetMethods(flags).Where(m => m.Name == name);

                foreach (var cand in candidates)
                {
                    if (cand.IsStatic == sig.Header.IsInstance) continue;
                    int candGenCount = cand.IsGenericMethodDefinition ? cand.GetGenericArguments().Length : 0;
                    if (candGenCount != sig.GenericParameterCount) continue;

                    var ps = cand.GetParameters();
                    if (ps.Length != sig.ParameterTypes.Length) continue;

                    bool allMatch = true;
                    for (int i = 0; i < ps.Length; i++)
                    {
                        if (!TypesEquivalentForMatch(ps[i].ParameterType, sig.ParameterTypes[i]))
                        {
                            allMatch = false;
                            break;
                        }
                    }
                    if (!allMatch) continue;

                    if (cand is MethodInfo mi && !TypesEquivalentForMatch(mi.ReturnType, sig.ReturnType))
                        continue;

                    return cand;
                }

                if (name == ".ctor" || name == ".cctor") break;
                cur = cur.BaseType;
            }

            return null;
        }

        private static bool SignaturesMatch(MethodSignature<Type> a, MethodSignature<Type> b)
        {
            if (a.Header.IsInstance != b.Header.IsInstance) return false;
            if (a.GenericParameterCount != b.GenericParameterCount) return false;
            if (a.ParameterTypes.Length != b.ParameterTypes.Length) return false;
            if (!TypesEquivalentForMatch(a.ReturnType, b.ReturnType)) return false;
            for (int i = 0; i < a.ParameterTypes.Length; i++)
            {
                if (!TypesEquivalentForMatch(a.ParameterTypes[i], b.ParameterTypes[i]))
                    return false;
            }
            return true;
        }

        private static bool TypesEquivalentForMatch(Type a, Type b)
        {
            if (a == b) return true;

            if (a.IsGenericParameter && a.DeclaringMethod != null && b is MethodGenericParamMarker mb)
                return a.GenericParameterPosition == mb.Position;
            if (b.IsGenericParameter && b.DeclaringMethod != null && a is MethodGenericParamMarker ma)
                return b.GenericParameterPosition == ma.Position;
            if (a is MethodGenericParamMarker ma2 && b is MethodGenericParamMarker mb2)
                return ma2.Position == mb2.Position;

            if (a.IsGenericParameter && b.IsGenericParameter &&
                a.DeclaringMethod == null && b.DeclaringMethod == null)
                return a.GenericParameterPosition == b.GenericParameterPosition;

            if (a.IsByRef != b.IsByRef) return false;
            if (a.IsByRef) return TypesEquivalentForMatch(a.GetElementType()!, b.GetElementType()!);

            if (a.IsPointer != b.IsPointer) return false;
            if (a.IsPointer) return TypesEquivalentForMatch(a.GetElementType()!, b.GetElementType()!);

            if (a.IsArray != b.IsArray) return false;
            if (a.IsArray)
            {
                return a.GetArrayRank() == b.GetArrayRank() &&
                       TypesEquivalentForMatch(a.GetElementType()!, b.GetElementType()!);
            }

            if (a.IsGenericType && b.IsGenericType)
            {
                if (a.GetGenericTypeDefinition() != b.GetGenericTypeDefinition()) return false;
                var aArgs = a.GetGenericArguments();
                var bArgs = b.GetGenericArguments();
                if (aArgs.Length != bArgs.Length) return false;
                for (int i = 0; i < aArgs.Length; i++)
                {
                    if (!TypesEquivalentForMatch(aArgs[i], bArgs[i])) return false;
                }
                return true;
            }

            return false;
        }

        private static bool ContainsUnbakedType(Type t)
        {
            if (t is TypeBuilder || t is GenericTypeParameterBuilder)
                return true;
            if (t.HasElementType)
                return ContainsUnbakedType(t.GetElementType()!);
            if (t.IsGenericType)
            {
                if (t.GetGenericTypeDefinition() is TypeBuilder) return true;
                foreach (var arg in t.GetGenericArguments())
                {
                    if (ContainsUnbakedType(arg)) return true;
                }
            }
            return false;
        }

        private readonly struct GenericContext
        {
            public static readonly GenericContext Empty = new GenericContext(Array.Empty<Type>(), Array.Empty<Type>());
            public readonly Type[] TypeParams;
            public readonly Type[] MethodParams;

            public GenericContext(Type[] typeParams, Type[] methodParams)
            {
                TypeParams = typeParams;
                MethodParams = methodParams;
            }
        }

        private sealed class MethodGenericParamMarker : TypeDelegator
        {
            private static readonly MethodGenericParamMarker[] Cache = Enumerable.Range(0, 16)
                .Select(i => new MethodGenericParamMarker(i)).ToArray();

            public int Position { get; }

            private MethodGenericParamMarker(int pos) : base(typeof(object))
            {
                Position = pos;
            }

            public static MethodGenericParamMarker For(int pos) =>
                pos < Cache.Length ? Cache[pos] : new MethodGenericParamMarker(pos);

            public override Type MakeArrayType() => new CompositeMarker(this, isArray: true, rank: 1);
            public override Type MakeArrayType(int rank) => new CompositeMarker(this, isArray: true, rank: rank);
            public override Type MakeByRefType() => new CompositeMarker(this, isByRef: true);
            public override Type MakePointerType() => new CompositeMarker(this, isPointer: true);
        }

        private sealed class CompositeMarker : TypeDelegator
        {
            private readonly Type _inner;
            private readonly bool _isArray;
            private readonly int _rank;
            private readonly bool _isByRef;
            private readonly bool _isPointer;

            public CompositeMarker(Type inner, bool isArray = false, int rank = 0, bool isByRef = false, bool isPointer = false)
                : base(typeof(object))
            {
                _inner = inner;
                _isArray = isArray;
                _rank = rank;
                _isByRef = isByRef;
                _isPointer = isPointer;
            }

            protected override bool HasElementTypeImpl() => true;
            protected override bool IsArrayImpl() => _isArray;
            public override int GetArrayRank() => _rank;
            protected override bool IsByRefImpl() => _isByRef;
            protected override bool IsPointerImpl() => _isPointer;
            public override Type GetElementType() => _inner;
            public override Type MakeByRefType() => new CompositeMarker(this, isByRef: true);
            public override Type MakeArrayType() => new CompositeMarker(this, isArray: true, rank: 1);
        }

        private sealed class GenericMarkerInstantiation : TypeDelegator
        {
            private readonly Type _genericDef;
            private readonly Type[] _args;

            public GenericMarkerInstantiation(Type genericDef, Type[] args) : base(genericDef)
            {
                _genericDef = genericDef;
                _args = args;
            }

            public override bool IsGenericType => true;
            public override bool IsGenericTypeDefinition => false;
            public override Type GetGenericTypeDefinition() => _genericDef;
            public override Type[] GetGenericArguments() => _args;
            public override Type MakeByRefType() => new CompositeMarker(this, isByRef: true);
            public override Type MakeArrayType() => new CompositeMarker(this, isArray: true, rank: 1);
        }

        private class SigTypeProvider : ISignatureTypeProvider<Type, GenericContext>
        {
            protected readonly RunAndCollectRebuilder Rebuilder;

            public SigTypeProvider(RunAndCollectRebuilder rebuilder)
            {
                Rebuilder = rebuilder;
            }

            public Type GetPrimitiveType(PrimitiveTypeCode typeCode) => typeCode switch
            {
                PrimitiveTypeCode.Void => typeof(void),
                PrimitiveTypeCode.Boolean => typeof(bool),
                PrimitiveTypeCode.Char => typeof(char),
                PrimitiveTypeCode.SByte => typeof(sbyte),
                PrimitiveTypeCode.Byte => typeof(byte),
                PrimitiveTypeCode.Int16 => typeof(short),
                PrimitiveTypeCode.UInt16 => typeof(ushort),
                PrimitiveTypeCode.Int32 => typeof(int),
                PrimitiveTypeCode.UInt32 => typeof(uint),
                PrimitiveTypeCode.Int64 => typeof(long),
                PrimitiveTypeCode.UInt64 => typeof(ulong),
                PrimitiveTypeCode.Single => typeof(float),
                PrimitiveTypeCode.Double => typeof(double),
                PrimitiveTypeCode.IntPtr => typeof(IntPtr),
                PrimitiveTypeCode.UIntPtr => typeof(UIntPtr),
                PrimitiveTypeCode.Object => typeof(object),
                PrimitiveTypeCode.String => typeof(string),
                PrimitiveTypeCode.TypedReference => typeof(TypedReference),
                _ => throw new NotSupportedException($"PrimitiveTypeCode {typeCode}")
            };

            public Type GetTypeFromDefinition(MetadataReader reader, TypeDefinitionHandle handle, byte rawTypeKind) =>
                Rebuilder._typeBuilders[handle];

            public Type GetTypeFromReference(MetadataReader reader, TypeReferenceHandle handle, byte rawTypeKind) =>
                Rebuilder.ResolveTypeRef(handle);

            public Type GetTypeFromSpecification(MetadataReader reader, GenericContext genericContext, TypeSpecificationHandle handle, byte rawTypeKind) =>
                reader.GetTypeSpecification(handle).DecodeSignature(this, genericContext);

            public virtual Type GetGenericInstantiation(Type genericType, ImmutableArray<Type> typeArguments) =>
                genericType.MakeGenericType(typeArguments.ToArray());

            public Type GetSZArrayType(Type elementType) => elementType.MakeArrayType();
            public Type GetArrayType(Type elementType, ArrayShape shape) => elementType.MakeArrayType(shape.Rank);
            public Type GetByReferenceType(Type elementType) => elementType.MakeByRefType();
            public Type GetPointerType(Type elementType) => elementType.MakePointerType();
            public Type GetGenericTypeParameter(GenericContext genericContext, int index) => genericContext.TypeParams[index];
            public virtual Type GetGenericMethodParameter(GenericContext genericContext, int index) => genericContext.MethodParams[index];
            public virtual Type GetPinnedType(Type elementType) => elementType;
            public Type GetModifiedType(Type modifier, Type unmodifiedType, bool isRequired) => unmodifiedType;
            public Type GetFunctionPointerType(MethodSignature<Type> signature) => typeof(IntPtr);
        }

        private sealed class MemberRefMatchSigProvider : SigTypeProvider
        {
            public MemberRefMatchSigProvider(RunAndCollectRebuilder rebuilder) : base(rebuilder) { }

            public override Type GetGenericMethodParameter(GenericContext genericContext, int index) =>
                MethodGenericParamMarker.For(index);

            public override Type GetGenericInstantiation(Type genericType, ImmutableArray<Type> typeArguments)
            {
                var arr = typeArguments.ToArray();
                if (arr.Any(ContainsMarker))
                    return new GenericMarkerInstantiation(genericType, arr);
                return genericType.MakeGenericType(arr);
            }

            private static bool ContainsMarker(Type t)
            {
                if (t is MethodGenericParamMarker || t is CompositeMarker || t is GenericMarkerInstantiation)
                    return true;
                if (t.HasElementType) return ContainsMarker(t.GetElementType()!);
                if (t.IsGenericType) return t.GetGenericArguments().Any(ContainsMarker);
                return false;
            }
        }

        private sealed class PinnedTypeWrapper : TypeDelegator
        {
            public Type Unwrapped { get; }
            public PinnedTypeWrapper(Type inner) : base(inner) => Unwrapped = inner;
        }

        private sealed class LocalPinSigProvider : SigTypeProvider
        {
            public LocalPinSigProvider(RunAndCollectRebuilder rebuilder) : base(rebuilder) { }

            public override Type GetPinnedType(Type elementType) => new PinnedTypeWrapper(elementType);
        }

        private sealed class CustomAttrTypeProvider : ICustomAttributeTypeProvider<Type>
        {
            private readonly RunAndCollectRebuilder _rebuilder;

            public CustomAttrTypeProvider(RunAndCollectRebuilder rebuilder) => _rebuilder = rebuilder;

            public Type GetPrimitiveType(PrimitiveTypeCode typeCode) => new SigTypeProvider(_rebuilder).GetPrimitiveType(typeCode);
            public Type GetSystemType() => typeof(Type);
            public Type GetSZArrayType(Type elementType) => elementType.MakeArrayType();
            public Type GetTypeFromDefinition(MetadataReader reader, TypeDefinitionHandle handle, byte rawTypeKind) =>
                _rebuilder._typeBuilders[handle];
            public Type GetTypeFromReference(MetadataReader reader, TypeReferenceHandle handle, byte rawTypeKind) =>
                _rebuilder.ResolveTypeRef(handle);

            public Type GetTypeFromSerializedName(string name)
            {
                var t = Type.GetType(name, throwOnError: false);
                if (t != null) return t;
                foreach (var tb in _rebuilder._typeBuilders.Values)
                {
                    if (tb.FullName == name) return tb;
                }
                foreach (var asm in AppDomain.CurrentDomain.GetAssemblies())
                {
                    t = asm.GetType(name, throwOnError: false);
                    if (t != null) return t;
                }
                return typeof(object);
            }

            public PrimitiveTypeCode GetUnderlyingEnumType(Type type)
            {
                Type underlying;
                if (type is TypeBuilder tb && _rebuilder._builderToHandle.TryGetValue(tb, out var h))
                {
                    var td = _rebuilder._md.GetTypeDefinition(h);
                    var valField = td.GetFields().Select(f => _rebuilder._fieldBuilders[f]).FirstOrDefault(f => f.Name == "value__");
                    underlying = valField?.FieldType ?? typeof(int);
                }
                else
                {
                    underlying = Enum.GetUnderlyingType(type);
                }

                if (underlying == typeof(byte)) return PrimitiveTypeCode.Byte;
                if (underlying == typeof(sbyte)) return PrimitiveTypeCode.SByte;
                if (underlying == typeof(short)) return PrimitiveTypeCode.Int16;
                if (underlying == typeof(ushort)) return PrimitiveTypeCode.UInt16;
                if (underlying == typeof(uint)) return PrimitiveTypeCode.UInt32;
                if (underlying == typeof(long)) return PrimitiveTypeCode.Int64;
                if (underlying == typeof(ulong)) return PrimitiveTypeCode.UInt64;
                return PrimitiveTypeCode.Int32;
            }

            public bool IsSystemType(Type type) => type == typeof(Type);
        }
    }
}
#endif
