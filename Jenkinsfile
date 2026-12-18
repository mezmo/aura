library 'magic-butler-catalogue'
def PROJECT_NAME = 'aura'
// One branch per release channel; see docs/design/release-channels.md.
def RELEASE_BRANCHES = ['main', 'beta', 'nightly']
def CURRENT_BRANCH = [env.CHANGE_BRANCH, env.BRANCH_NAME]?.find{branch -> branch != null}
def DOCKER_REPO = "docker.io/mezmo"
def BUILD_SLUG = slugify(env.BUILD_TAG)
// Whether the head commit's message holds [skip ci].
def HEAD_SKIPS_CI = false

def RELEASE_CREDENTIALS = [
   usernamePassword(
     credentialsId: 'github-app-key-mezmo-aura',
     passwordVariable: 'GITHUB_TOKEN',
     usernameVariable: 'GITHUB_APP'
   ),
   string(
     credentialsId: 'cloudsmith-api-key',
     variable: 'CLOUDSMITH_API_KEY'
   )
]

pipeline {
  agent {
    node {
      label 'ec2-fleet-oss'
      customWorkspace("/tmp/workspace/${BUILD_SLUG}")
    }
  }

  parameters {
    string(name: 'SANITY_BUILD', defaultValue: '', description: 'This is a scheduled sanity build that skips releasing.')
  }

  tools {
    nodejs 'NodeJS 24'
  }

  options {
    timeout time: 90, unit: 'MINUTES'
    timestamps()
    ansiColor 'xterm'
    // On a release branch, don't abort: main pushes a [skip ci] version commit
    // that spawns a follow-on build, and aborting would mark the still-publishing
    // release build as superseded. Serializing also stops an older build from
    // moving a channel tag after a newer one. Other branches abort stale builds.
    disableConcurrentBuilds(abortPrevious: !RELEASE_BRANCHES.contains(env.BRANCH_NAME))
    buildDiscarder(
      logRotator(
        numToKeepStr: RELEASE_BRANCHES.contains(env.BRANCH_NAME) ? '30' : '5',
        artifactNumToKeepStr: RELEASE_BRANCHES.contains(env.BRANCH_NAME) ? '30' : '5'
      )
    )
  }

  environment {
    RUSTUP_HOME = "${env.WORKSPACE}/.rustup"
    CARGO_HOME = "${env.WORKSPACE}/.cargo"
    FEATURE_TAG = slugify("${CURRENT_BRANCH}-${BUILD_NUMBER}")
    GIT_AUTHOR_NAME = 'Mezmo Bot'
    GIT_AUTHOR_EMAIL = 'bot@mezmo.com'
    GIT_COMMITTER_NAME = 'Mezmo Bot'
    GIT_COMMITTER_EMAIL = 'bot@mezmo.com'
    ENABLE_DOCKER = 'true'
    GITHUB_ACTION = 'yes'
    // Image tags produced by Build Images and consumed by compose; derived
    // once here so make and compose never re-derive the slug.
    AURA_SERVER_IMAGE = "local/aura-server:${BUILD_SLUG}"
    AURA_TEST_IMAGE = "local/aura-test:${BUILD_SLUG}"
    BUILD_CACHE_BUCKET = 'ci-oss-build-cache-483535019806-us-east-1-an'
    BUILD_CACHE_REGION = 'us-east-1'
  }


  post {
    always {
      script {
        jiraSendBuildInfo site: 'logdna.atlassian.net'
        archiveArtifacts allowEmptyArchive: true, artifacts: 'report/ci/**', caseSensitive: false, followSymlinks: false
        sh 'make clean'
        if (env.SANITY_BUILD == 'true') {
          notifySlack(
            currentBuild.currentResult,
            [
              channel: '#proj-ai-chatbot',
              tokenCredentialId: 'qa-slack-token'
            ],
            "`${PROJECT_NAME}` sanity build took ${currentBuild.durationString.replaceFirst(' and counting', '')}."
          )
        }
      }
    }
  }

  stages {
    stage('Check CI run conditions') {
      when {
        beforeAgent true
        not {
          anyOf {
            expression { RELEASE_BRANCHES.contains(env.BRANCH_NAME) }
            changeRequest()
            triggeredBy cause: "UserIdCause"
          }
        }
      }

      steps {
        script {
          currentBuild.result = 'ABORTED'
          error("Aborting the build due to no open PR")
        }
      }
    }

    stage('Setup') {
      steps{
        script {
          // Only the head commit counts. A build's changelog holds every
          // commit since the branch's last build, so a merge from another
          // branch can carry in a copy of a [skip ci] release commit.
          HEAD_SKIPS_CI = sh(script: 'git log -1 --format=%B', returnStdout: true)
            .contains('[skip ci]')
        }
        sh 'make setup'
      }
    } // end setup

    stage('ChangeSet Validation') {
      parallel {
        stage("Conventional Commit Check") {
          steps {
            script {
              // There isn't an actual file in the repo for github to associate errors / annotations with
              // so we have to report a little more manually for commitlint
              withReport('Commitlint', 'make lint-commits', {
                if (fileExists('report/ci/checkstyle.json')) {
                  def report = readJSON file: 'report/ci/checkstyle.json'
                  publishChecks(
                    name: report.name,
                    title: report.title,
                    summary: report.summary,
                    text: report.text,
                    conclusion: report.conclusion,
                    status: 'COMPLETED',
                  )

                  // Fail the Jenkins step if there are any ERROR severity issues
                  def errorCount = report.issues?.count { it.severity == 'ERROR' } ?: 0
                  if (errorCount > 0) {
                    throw new ManualCheckException("Commitlint check failed with ${errorCount} error(s)")
                  }
                }
              })
            }
          }
        } // End Commitlint

        stage("Style Check") {
          steps {
            withChecks('rustfmt') {
              sh "make fmt-rust"
              recordIssues( // needs to be in the same block as withChecks
                tool: checkStyle(pattern: 'report/ci/rustfmt.xml'),
                id: 'rustfmt',
                name: 'rustfmt',
                enabledForFailure: true,
                sourceDirectories: [[path: '.']],
                checksAnnotationScope: 'ALL',
                qualityGates: [[threshold: 1, type: 'TOTAL', criticality: 'FAILURE']]
              )
            }
          }
        } // end rustfmt

        stage("Workspace Hack Check") {
          steps {
            sh "make lint-hakari"
          }
        } // end workspace-hack

        stage("Docker Lint") {
          steps {
            withChecks('hadolint') {
              sh script: "make lint-docker", returnStatus: true
              recordIssues( // needs to be in same block as withChecks
                tool: hadoLint(pattern: 'report/ci/hadolint.json'),
                id: 'hadolint',
                name: 'hadolint lint',
                enabledForFailure: true,
                sourceDirectories: [[path: '.']],
                checksAnnotationScope: 'ALL',
                qualityGates: [[
                  threshold: 1,
                  type: 'TOTAL',
                  criticality: 'FAILURE'
                ]]
              )
            }
          }
        }
      } // End Parallel
    } // End Validate

    stage('Build Images') {
      // Preloaded tags are consumed by the Build, Lint and Test stage.
      when {
        beforeAgent true
        allOf {
          not {
            expression { HEAD_SKIPS_CI }
          }
          // rustfmt and hadolint fail through quality gates, which mark the
          // build without throwing; this skips the expensive work after them.
          expression { currentBuild.currentResult == 'SUCCESS' }
        }
      }

      options {
        // Seed runs pay two cold dependency cooks plus S3 uploads.
        timeout(time: 50, unit: 'MINUTES')
      }

      environment {
        BUILD_CACHE_PREFIX = 'aura/buildkit/'
        CACHE_BUILDER = "aura-s3-${BUILD_SLUG}"
      }

      steps {
        script {
          // Authenticated pulls avoid Docker Hub rate limits on shared fleet egress.
          docker.withRegistry(
              'https://index.docker.io/v1/',
              'dockerhub-token-mezmo'
          ) {
            withCredentials([
              aws(
                credentialsId: 'oss-aws-build-cache',
                accessKeyVariable: 'AWS_ACCESS_KEY_ID',
                secretKeyVariable: 'AWS_SECRET_ACCESS_KEY'
              )
            ]) {
              sh 'make build-images'
            }
          }
        }
      }

      post {
        always {
          sh 'docker buildx rm "$CACHE_BUILDER" >/dev/null 2>&1 || true'
        }
      }
    }

    stage('Verify') {
      parallel {
        // Steps exec into the CI runner (compose/test-ci.yml); each reports its own check.
        stage('Build, Lint and Test') {
          when {
            beforeAgent true
            allOf {
              not {
                expression { HEAD_SKIPS_CI }
              }
              // Skipped with Build Images, whose tags it consumes.
              expression { currentBuild.currentResult == 'SUCCESS' }
            }
          }

          environment {
            MOCK_MCP_IMAGE = 'mezmo/aura-mock-mcp:latest'
            // The plain daemon cannot read the S3 layer cache, so a rebuild
            // would be a silent ~30min uncached build. --no-build consumes
            // the Build Images tags and fails fast if one is missing.
            COMPOSE_BUILD = '--no-build'
            // sccache for the in-container compiles; compose maps this AURA_
            // toggle onto the cargo wrapper.
            AURA_RUSTC_WORKSPACE_WRAPPER = 'sccache'
            SCCACHE_BUCKET = "${BUILD_CACHE_BUCKET}"
            SCCACHE_REGION = "${BUILD_CACHE_REGION}"
            SCCACHE_S3_KEY_PREFIX = 'aura/sccache/'
          }

          stages {
            stage('Start Test Environment') {
              steps {
                sh 'mkdir -p report'
                script {
                  // Authenticated pulls avoid Docker Hub rate limits on shared fleet egress.
                  docker.withRegistry(
                      'https://index.docker.io/v1/',
                      'dockerhub-token-mezmo'
                  ) {
                    // Containers capture their environment at creation, so the
                    // credentials only need binding while the project starts.
                    withCredentials([
                      aws(
                        credentialsId: 'oss-aws-build-cache',
                        accessKeyVariable: 'AWS_ACCESS_KEY_ID',
                        secretKeyVariable: 'AWS_SECRET_ACCESS_KEY'
                      )
                    ]) {
                      sh 'make test-integration-up'
                    }
                  }
                }
              }
            }

            stage('Rust Build') {
              steps {
                script {
                  withReport('build', 'make build-rust-ci')
                }
              }
            }

            stage('Rust Lint') {
              steps {
                withChecks('clippy') {
                  sh script: "make lint-rust-ci", returnStatus: true
                  recordIssues( // needs to be in same block as withChecks
                    tool: cargo(pattern: 'report/ci/clippy.json'),
                    id: 'clippy',
                    name: 'clippy lint',
                    enabledForFailure: true,
                    sourceDirectories: [[path: '.']],
                    checksAnnotationScope: 'ALL',
                    qualityGates: [[
                      threshold: 1,
                      type: 'TOTAL',
                      criticality: 'FAILURE'
                    ]]
                  )
                }
              }
            } // End Clippy

            // See compose/test-ci.yml for where the server's binary comes from.
            stage('Start Server') {
              steps {
                script {
                  // Pulls mock-mcp; authenticated to avoid Docker Hub rate limits.
                  docker.withRegistry(
                      'https://index.docker.io/v1/',
                      'dockerhub-token-mezmo'
                  ) {
                    withCredentials([
                      string(credentialsId: 'openai-api-key', variable: 'OPENAI_API_KEY')
                    ]) {
                      sh 'make test-integration-server-up'
                    }
                  }
                }
              }
            }

            stage('Integration Tests') {
              steps {
                script {
                  withReport('coverage', 'make test-integration-ci') {
                    sh 'make clean-profile'
                    recordCoverage(
                      tools: [[parser: 'COBERTURA', pattern: 'report/ci/cobertura.xml']],
                      checksAnnotationScope: 'MODIFIED_LINES',
                      sourceDirectories: [[path: '.']],
                      enabledForFailure: true,
                      ignoreParsingErrors: true,
                      id: 'coverage',
                      name: 'coverage'
                      // qualityGates: [[threshold: 80.0, metric: 'LINE', baseline: 'PROJECT', unstable: false]]
                    )
                  }
                }
              }
              post {
                always {
                  script {
                    if (fileExists('report/ci/junit.xml')) {
                      junit testResults: 'report/ci/junit.xml', allowEmptyResults: true
                    }
                  }
                  publishHTML target: [
                    allowMissing: false,
                    alwaysLinkToLastBuild: false,
                    keepAll: true,
                    reportDir: 'report/ci/html',
                    reportFiles: '*.html',
                    reportName: "coverage-${BUILD_TAG}"
                  ]
                }
              }
            }
          }

          post {
            always {
              sh 'make test-integration-down'
            }
          }
        }

        // Release preview: confirms commits parse, a version computes, and the
        // package publish authenticates. The test lane builds from the test
        // image's copy of the crates, so rewriting versions here cannot reach it.
        stage('Release Dry Run') {
          when {
            beforeAgent true
            not {
              anyOf {
                expression { HEAD_SKIPS_CI }
                expression { RELEASE_BRANCHES.contains(CURRENT_BRANCH) }
              }
            }
          }

          environment {
            GIT_BRANCH = "${CURRENT_BRANCH}"
            BRANCH_NAME = "${CURRENT_BRANCH}"
            SCCACHE_BUCKET = "${BUILD_CACHE_BUCKET}"
            SCCACHE_REGION = "${BUILD_CACHE_REGION}"
            SCCACHE_S3_KEY_PREFIX = 'aura/sccache/'
          }

          steps {
            script {
              // This stage commits and rewrites crate versions in the workspace
              // that later stages build from, so the tree is restored once the dry
              // run is done with it.
              def startSha = sh(script: 'git rev-parse HEAD', returnStdout: true).trim()
              try {
                sh 'git checkout -B "$BRANCH_NAME"'

                // A breaking empty commit guarantees a version is computed, so the
                // verify path runs on every change request.
                sh "git commit --allow-empty -m 'feat!: exercise the release dry run' -m 'BREAKING CHANGE: forced bump'"

                def nextVersion = sh(
                  script: "npm run --silent release:version 'file://${env.WORKSPACE}'",
                  returnStdout: true
                ).trim()
                if (!nextVersion) {
                  error('Release dry run computed no version')
                }
                echo "Release dry run version: ${nextVersion}"

                sh "./scripts/set-version.sh ${nextVersion}"

                // One arch, so verifyReleaseCmd has a real package to dry-run push.
                withCredentials([
                  aws(
                    credentialsId: 'oss-aws-build-cache',
                    accessKeyVariable: 'AWS_ACCESS_KEY_ID',
                    secretKeyVariable: 'AWS_SECRET_ACCESS_KEY'
                  )
                ]) {
                  withEnv(['AURA_RUSTC_WRAPPER=sccache']) {
                    sh 'make build-binary-linux-amd64'
                  }
                }

                sh "ARCHS=amd64 make build-packages"

                // --branches makes the branch under test releasable. The branch
                // reaches the shell as a quoted env var, never as interpolated
                // text: a change request controls its own source branch name, and
                // git permits ; $() ` and | in one.
                withCredentials(RELEASE_CREDENTIALS) {
                  withReport('Release Test', 'npm run release:dry -- --repository-url="file://$WORKSPACE" --branches="$BRANCH_NAME" --plugins @semantic-release/commit-analyzer @semantic-release/exec')
                }
              } finally {
                sh "git reset --hard ${startSha}"
              }
            }
          }
        }
      }
    }

    stage('Feature Build') {
      when {
        expression {
          CURRENT_BRANCH ==~ /feature\/(([A-Z]{2,5}-\d+.*)|aura-next(-.*)?)/
        }
      }

      steps {
        script {
          docker.withRegistry(
              'https://index.docker.io/v1/',
              'dockerhub-token-mezmo'
          ) {
            withReport('Feature Container Build', null, {
              buildx.build(
                  project: PROJECT_NAME
                , push: true
                , tags: [FEATURE_TAG]
                , dockerfile: "Dockerfile"
                , args: [RELEASE_VERSION: FEATURE_TAG]
                , docker_repo: DOCKER_REPO
              )
              publishChecks(
                  name: 'Feature Container Build'
                , conclusion: 'SUCCESS'
                , summary: 'Publish succeeded!'
              )
            })
          }
        }
      }
    }

    stage('Release') {
      when {
        beforeAgent true
        expression { RELEASE_BRANCHES.contains(env.BRANCH_NAME) }
        not {
          anyOf {
            expression { HEAD_SKIPS_CI }
            environment name: 'SANITY_BUILD', value: 'true'
          }
        }
      }

      stages {
        stage('Compute Release Version') {
          environment {
            GIT_BRANCH = "${CURRENT_BRANCH}"
            BRANCH_NAME = "${CURRENT_BRANCH}"
          }

          steps {
            // The Jenkins checkout is detached, so the branch being released
            // has no local ref and semantic-release fails with
            // ERELEASEBRANCHES on an empty branch list.
            sh "git checkout -B ${CURRENT_BRANCH}"

            // semantic-release keeps only the configured branches the repo
            // actually has, and release:version reads the workspace as a
            // file:// remote, so without a local main ref a prerelease branch
            // fails the same way.
            sh '''
              set -eu
              for branch in main nightly beta; do
                if git show-ref --verify --quiet "refs/heads/${branch}"; then
                  continue
                fi
                if git show-ref --verify --quiet "refs/remotes/origin/${branch}"; then
                  git branch "${branch}" "refs/remotes/origin/${branch}"
                  continue
                fi
                git fetch --no-tags --quiet origin "+refs/heads/${branch}:refs/heads/${branch}" || echo "note: ${branch} has no ref in this workspace" >&2
              done
            '''

            script {
              withCredentials(RELEASE_CREDENTIALS) {
                env.NEXT_RELEASE_VERSION = sh(
                  script: 'npm run --silent release:version',
                  returnStdout: true
                ).trim()
              }

              // Clearing the version skips every stage below. Exit 10 is the
              // stale verdict; anything else non-zero means the check could
              // not run and must not read as a release-worthy branch.
              if (env.NEXT_RELEASE_VERSION && env.BRANCH_NAME != 'main') {
                def baseline = sh(
                  script: './scripts/check-release-baseline.sh',
                  returnStatus: true
                )
                if (baseline == 10) {
                  env.NEXT_RELEASE_VERSION = ''
                  unstable("${env.BRANCH_NAME} is behind main's release tag; merge the sync pull request before releasing")
                } else if (baseline != 0) {
                  error("check-release-baseline.sh could not evaluate ${env.BRANCH_NAME} (exit ${baseline})")
                }
              }

              echo env.NEXT_RELEASE_VERSION ? "Release version: ${env.NEXT_RELEASE_VERSION}" : 'No release version determined; skipping build'
            }
          }
        }

        stage('Build Release Artifacts') {
          when {
            allOf {
              expression { env.NEXT_RELEASE_VERSION }
              expression { env.BRANCH_NAME != 'nightly' }
            }
          }

          parallel {
            stage('Build Linux Artifacts') {
              environment {
                SCCACHE_BUCKET = "${BUILD_CACHE_BUCKET}"
                SCCACHE_REGION = "${BUILD_CACHE_REGION}"
                SCCACHE_S3_KEY_PREFIX = 'aura/sccache/'
              }
              steps {
                sh './scripts/set-version.sh "$NEXT_RELEASE_VERSION"'
                script {
                  withCredentials([
                    aws(
                      credentialsId: 'oss-aws-build-cache',
                      accessKeyVariable: 'AWS_ACCESS_KEY_ID',
                      secretKeyVariable: 'AWS_SECRET_ACCESS_KEY'
                    )
                  ]) {
                    // sccache reaches its S3 cache with the credentials bound
                    // above, so enable the wrapper only inside this block.
                    // Stage-wide it would route the credential-free
                    // set-version step through sccache and time out on the
                    // IMDS credential fallback.
                    withEnv(['AURA_RUSTC_WRAPPER=sccache']) {
                      sh 'make build-binaries-linux'
                    }
                  }
                }

                stash(
                  name: 'linux-release-artifacts',
                  includes: 'dist/**',
                  allowEmpty: false
                )
              }
            }

            stage('Build Darwin Artifacts') {
              agent {
                node {
                  label 'ec2-fleet-oss-macos'
                  customWorkspace("/tmp/workspace/${BUILD_SLUG}-darwin")
                }
              }

              environment {
                ENABLE_DOCKER = 'false'
                SCCACHE_BUCKET = "${BUILD_CACHE_BUCKET}"
                SCCACHE_REGION = "${BUILD_CACHE_REGION}"
                SCCACHE_S3_KEY_PREFIX = 'aura/sccache/'
                SIGNING_KEYCHAIN = "/tmp/aura-signing-release-${BUILD_SLUG}.keychain-db"
              }

              steps {
                sh './scripts/set-version.sh "$NEXT_RELEASE_VERSION"'
                script {
                  withCredentials([
                    aws(
                      credentialsId: 'oss-aws-build-cache',
                      accessKeyVariable: 'AWS_ACCESS_KEY_ID',
                      secretKeyVariable: 'AWS_SECRET_ACCESS_KEY'
                    )
                  ]) {
                    // sccache reaches its S3 cache with the credentials bound
                    // above, so enable the wrapper only inside this block.
                    // Stage-wide it would route the credential-free
                    // set-version step through sccache and time out on the
                    // IMDS credential fallback.
                    withEnv(['AURA_RUSTC_WRAPPER=sccache']) {
                      sh 'make build-binaries-darwin'
                    }
                  }

                  withCredentials([
                    certificate(
                      credentialsId: 'apple-signing-certificate',
                      keystoreVariable: 'APPLE_CERT_P12',
                      passwordVariable: 'APPLE_CERT_PASSWORD'
                    ),
                    string(credentialsId: 'apple-notarytool-password', variable: 'NOTARY_PASSWORD')
                  ]) {
                    withEnv([
                      'NOTARY_APPLE_ID=apps+dev@logdna.com',
                      'NOTARY_TEAM_ID=TT7664HMU3'
                    ]) {
                      // Sign and notarize via a throwaway keychain; the stage post
                      // step deletes it.
                      sh '''
                        set -eu
                        KEYCHAIN_PW="aura-ci"
                        security create-keychain -p "$KEYCHAIN_PW" "$SIGNING_KEYCHAIN"
                        security set-keychain-settings "$SIGNING_KEYCHAIN"
                        security unlock-keychain -p "$KEYCHAIN_PW" "$SIGNING_KEYCHAIN"
                        security list-keychains -d user -s "$SIGNING_KEYCHAIN" $(security list-keychains -d user | sed 's/"//g')
                        security import "$APPLE_CERT_P12" -f pkcs12 -k "$SIGNING_KEYCHAIN" -P "$APPLE_CERT_PASSWORD" -T /usr/bin/codesign
                        security set-key-partition-list -S apple-tool:,apple: -k "$KEYCHAIN_PW" "$SIGNING_KEYCHAIN" >/dev/null
                        CODESIGN_IDENTITY=$(security find-identity -v -p codesigning "$SIGNING_KEYCHAIN" | awk '/Developer ID Application/ {print $2; exit}')
                        if [ -z "$CODESIGN_IDENTITY" ]; then
                          echo "no valid Developer ID Application identity in keychain" >&2
                          security find-identity -p codesigning "$SIGNING_KEYCHAIN" >&2
                          exit 1
                        fi
                        make sign-release-binaries-darwin CODESIGN_IDENTITY="$CODESIGN_IDENTITY"
                      '''
                    }
                  }
                }

                stash(
                  name: 'darwin-release-artifacts',
                  includes: 'dist/**',
                  allowEmpty: false
                )
              }

              post {
                always {
                  sh 'security delete-keychain "$SIGNING_KEYCHAIN" 2>/dev/null || true'
                  sh 'make clean'
                }
              }
            }
          }
        }

        stage('Semantic Release') {
          when {
            expression { env.NEXT_RELEASE_VERSION }
          }

          steps {
            script {
              if (env.BRANCH_NAME != 'nightly') {
                sh 'rm -rf dist'
                sh 'mkdir -p dist'

                unstash 'linux-release-artifacts'
                unstash 'darwin-release-artifacts'

                sh 'make release-artifacts PACKAGE_VERSION="$NEXT_RELEASE_VERSION"'
              }

              docker.withRegistry(
                'https://index.docker.io/v1/',
                'dockerhub-token-mezmo'
              ) {
                withCredentials(RELEASE_CREDENTIALS) {
                  buildx(
                    tooling: true,
                    project: PROJECT_NAME,
                    versionFn: { -> npm.semver().version }
                  ) {
                    withReport('Release', 'npm run release')
                  }
                }
              }
            }
          }
        }
      }
    }
  }
}

// Custom exception to signal that a check has already been published manually
// and withReport should not publish a console output check
class ManualCheckException extends Exception {
  ManualCheckException(String message) {
    super(message)
  }
}

/**
 * Execute a command and publish GitHub check results based on the outcome.
 *
 * This function wraps command execution with automatic GitHub check publishing.
 * It captures command output and publishes appropriate check results based on
 * success or failure.
 *
 * @param checkName String - The name of the GitHub check to publish
 * @param command String - The shell command to execute
 * @param callback Closure (optional) - A callback to execute after the command succeeds.
 *                 Used for custom check publishing when structured reports are available.
 *
 * Usage:
 *
 * 1. Simple usage (automatic check publishing):
 *    withReport('My Check', 'make test')
 *    // Publishes SUCCESS check if command succeeds, FAILURE with console output if it fails
 *
 * 2. Custom check publishing (with callback):
 *    withReport('Lint Check', 'make lint', {
 *      def report = readJSON file: 'report.json'
 *      publishChecks(
 *        name: report.name,
 *        summary: report.summary,
 *        conclusion: report.conclusion
 *      )
 *      // To fail the step after publishing a custom check, throw ManualCheckException
 *      if (report.hasErrors) {
 *        throw new ManualCheckException("Check failed with ${report.errorCount} errors")
 *      }
 *    })
 *
 * Error Handling:
 * - If the command fails, publishes a FAILURE check with console output and re-throws
 * - If the callback throws ManualCheckException, re-throws without publishing (check already published)
 * - If the callback throws any other exception, publishes FAILURE check with console output
 *
 * @throws ManualCheckException when callback signals check was already published
 * @throws Exception when command or callback fails
 */
def withReport(checkName, command, callback = null) {
  def logFile = "output-${checkName.replaceAll(/[^a-zA-Z0-9]/, "_")}.log"
  publishChecks(name: checkName, status: 'IN_PROGRESS', title: 'Running...')

  try {
    if (command) {
      sh script: "set -o pipefail; ${command} 2>&1 | tee ${logFile}"
    }
    if(callback) {
      callback()
    } else {
      publishChecks(name: checkName, conclusion: 'SUCCESS', summary: 'Check passed!')
    }
  } catch (ManualCheckException e) {
    // Check was already published by callback, just re-throw to fail the step
    throw e
  } catch (Exception e) {
    def consoleOutput = readFile(logFile).trim()
    publishChecks(
      name: checkName,
      conclusion: 'FAILURE',
      summary: "Command failed: ${e.message}",
      text: "### Console Output\n```\n${consoleOutput}\n```"
    )

    // throwing will trigger the FAILURE check state
    throw e
  } finally {
    sh "rm -f ${logFile}"
  }
}
