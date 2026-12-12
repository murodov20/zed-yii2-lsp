<?php

return [
    'id' => 'moves',
    'basePath' => dirname(__DIR__),
    'components' => [
        'request' => ['cookieValidationKey' => 'test-key'],
        'mailer' => ['class' => 'yii\symfonymailer\Mailer'],
    ],
];
