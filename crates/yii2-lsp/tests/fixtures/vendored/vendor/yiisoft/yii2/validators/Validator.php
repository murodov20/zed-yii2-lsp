<?php

namespace yii\validators;

use yii\base\Component;

class Validator extends Component
{
    /** @var string|null User-defined error message */
    public $message;
    public $skipOnEmpty = true;
}
