# ProGuard / R8 rules for AgentsDock v2 native Kotlin/Compose + Rust JNI APK.
# Keep all 13 JNI native entrypoints on com.agentsdock.v2.core.NativeBridge intact.

-keep class com.agentsdock.v2.core.NativeBridge {
    public static native <methods>;
    public static <methods>;
}

-keepclasseswithmembernames,includedescriptorclasses class * {
    native <methods>;
}

-keepattributes Signature,InnerClasses,EnclosingMethod,*Annotation*
-dontwarn java.lang.invoke.StringConcatFactory
