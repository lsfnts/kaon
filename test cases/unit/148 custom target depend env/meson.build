project('custom target depend env')

custom_target(
  output: 'out.txt',
  command: [
    import('python').find_installation(),
    files('gen.py'),
    '@OUTPUT@',
  ],
  depend_env: ['KAON_TEST_A', 'KAON_TEST_B'],
  build_by_default: true,
)
