using Autodesk.Revit.DB;

namespace RvtHarness.Host
{
    internal static class ElementIdCompat
    {
        public static long ToInt64(this ElementId id)
        {
#if REVIT2024_OR_GREATER
            return id.Value;
#else
            return id.IntegerValue;
#endif
        }

        public static ElementId FromInt64(long value)
        {
#if REVIT2024_OR_GREATER
            return new ElementId(value);
#else
            return value >= int.MinValue && value <= int.MaxValue
                ? new ElementId((int)value)
                : ElementId.InvalidElementId;
#endif
        }
    }
}
