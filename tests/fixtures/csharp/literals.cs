// Strings and comments that contain code, quotes and braces.
namespace Acme.Literals
{
    public class Literals
    {
        private const string Brace = "}", Quote = "\"}", Backslash = "\\", Empty = "";
        private const char A = '}', B = '\'', C = '"', D = '\\', E = '\u007D', F = '{';
        private const string Path = @"C:\temp\", Quoted = @"say ""}"" \";
        public string Interpolated(int x) => $"{x} {{ }} {x:0.00} {(x > 1 ? "}" : "{")} {$"{x}{"}"}"}";
        public string VerbatimInterpolated(int x) => $@"\{x}\ ""{x}"" {{";
        public string OtherOrder(int x) => @$"\{x}\";
        public string MultiLine => @"
            public class NotAClass
            {
                public void NotAMethod() {
        ";
        public string Raw => """
            { "json": "}" , "quoted": "" }
            public class NotAClass {
            """;
        public string LongerRaw => """"
            """ still inside """
            """";
        public string RawInterpolated(int x) => $$"""
            { "value": {{x}}, "text": "{{(x > 1 ? "}}" : "{")}}", "single": {x} }
            """;
        public string OneLineRaw => """a "quoted" }""";
        public byte[] Utf8 => "}"u8.ToArray();
        public string Format(DateTime time) => $"{time:hh\:mm} {time,10:yyyy}";
        public string Lambda(int[] x) => $"{string.Join(", ", x.Select(y => { return $"<{y}>"; }))}";
        /* } public void NotAMethod() { */
        public void AfterComment() /* { */ // {
        {
            // it's an apostrophe }
            var url = "http://example.com/*"; // */ }
            var number = 1_000.5e-3f + 0xF_Fu + 'a'; /**/
        }
        /** Documentation } */
        /// <code>if (x) { </code>
        public void Last() { }
    }
}
