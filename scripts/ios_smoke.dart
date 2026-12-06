import 'dart:convert';
import 'dart:ffi';
import 'dart:io';

import 'package:flutter/widgets.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated_io.dart';

import 'src/rust/api.dart' as core;
import 'src/rust/frb_generated.dart';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  var status = 'Checking core';
  Map<String, Object?> result;
  try {
    if (!Platform.isIOS) throw StateError('An iOS host is required');
    final library = DynamicLibrary.process();
    const requiredSymbols = String.fromEnvironment('CORE_REQUIRED_SYMBOLS');
    if (requiredSymbols.isEmpty) throw StateError('Missing symbol contract');
    for (final symbol in requiredSymbols.split(',')) {
      if (!library.providesSymbol(symbol)) {
        throw StateError('Missing process symbol: $symbol');
      }
    }
    final arch = switch (Abi.current()) {
      Abi.iosArm64 => 'arm64',
      Abi.iosX64 => 'x86_64',
      final other => throw StateError('Unexpected ABI: $other'),
    };
    if (arch != const String.fromEnvironment('CORE_EXPECTED_ARCH')) {
      throw StateError('Wrong host architecture: $arch');
    }
    final hash = library.lookupFunction<Int32 Function(), int Function()>(
      'frb_get_rust_content_hash',
    )();
    if (hash != const int.fromEnvironment('CORE_EXPECTED_HASH')) {
      throw StateError('Wrong FRB content hash: $hash');
    }
    await RustLib.init(
      externalLibrary: ExternalLibrary.process(iKnowHowToUseIt: true),
    ).timeout(const Duration(seconds: 30));
    final version = await core.version().timeout(const Duration(seconds: 30));
    if (version != const String.fromEnvironment('CORE_EXPECTED_VERSION')) {
      throw StateError('Wrong core version: $version');
    }
    result = {'ok': true, 'arch': arch, 'hash': hash, 'version': version};
    status = 'Core loaded\n$version\nFRB $hash\n$arch';
  } catch (error, stack) {
    result = {'ok': false, 'error': '$error', 'stack': '$stack'};
    status = 'Core rejected\n$error';
  }
  // The runner only accepts this marker after the real iOS process calls FRB.
  // ignore: avoid_print
  print('NOVEL_CORE_IOS_SMOKE ${jsonEncode(result)}');
  runApp(
    Directionality(
      textDirection: TextDirection.ltr,
      child: ColoredBox(
        color: const Color(0xFFFFFFFF),
        child: Center(
          child: Text(status, style: const TextStyle(color: Color(0xFF000000))),
        ),
      ),
    ),
  );
}
